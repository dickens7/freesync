use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use freesync_identity::{
    DeviceIdentity, PairingTranscript, TrustStore, TrustedDevice, device_id_for_public_key,
    is_valid_public_key, verify_pairing_confirm_signature, verify_pairing_result_signature,
    verify_pairing_signature,
};
use freesync_protocol::{PROTOCOL_VERSION, PairingRequest, PairingResponse};
use getrandom::fill;
use serde_json::from_str;
use thiserror::Error;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::time::timeout;

pub const MAX_PAIRING_LINE_BYTES: usize = 16 * 1024;
const PAIRING_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const PAIRING_IO_TIMEOUT: Duration = Duration::from_secs(10);
const PAIRING_APPROVAL_TIMEOUT: Duration = Duration::from_secs(70);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingCandidate {
    pub session_id: String,
    pub device_id: String,
    pub device_name: String,
    pub public_key: [u8; 32],
    pub comparison_code: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerIdentity {
    pub device_id: String,
    pub device_name: String,
    pub public_key: [u8; 32],
    pub session_port: u16,
}

pub trait PairingApproval: Send + Sync {
    fn approve(&self, candidate: &PairingCandidate) -> bool;
}

pub struct RejectAllApproval;

impl PairingApproval for RejectAllApproval {
    fn approve(&self, _candidate: &PairingCandidate) -> bool {
        false
    }
}

#[derive(Debug, Error)]
pub enum PairingError {
    #[error("pairing IO failed: {0}")]
    Io(#[from] std::io::Error),

    #[error("pairing protocol failed: {0}")]
    Protocol(String),

    #[error("identity verification failed")]
    IdentityVerification,

    #[error("random source failed: {0}")]
    Random(#[from] getrandom::Error),

    #[error("identity store failed: {0}")]
    Identity(#[from] freesync_identity::IdentityError),
}

pub struct PairingServer {
    listener: TcpListener,
    identity: DeviceIdentity,
    device_name: String,
    trust_store: TrustStore,
    approval: Arc<dyn PairingApproval>,
    session_port: u16,
}

impl PairingServer {
    pub async fn bind(
        address: SocketAddr,
        identity: DeviceIdentity,
        device_name: String,
        trust_store: TrustStore,
        approval: Arc<dyn PairingApproval>,
        session_port: u16,
    ) -> Result<Self, PairingError> {
        Ok(Self {
            listener: TcpListener::bind(address).await?,
            identity,
            device_name,
            trust_store,
            approval,
            session_port,
        })
    }

    pub fn local_addr(&self) -> Result<SocketAddr, PairingError> {
        Ok(self.listener.local_addr()?)
    }

    pub async fn accept_stream(&self) -> Result<(TcpStream, SocketAddr), PairingError> {
        Ok(self.listener.accept().await?)
    }

    pub async fn accept_once(&self) -> Result<(), PairingError> {
        let (stream, _) = self.listener.accept().await?;
        self.handle_stream(stream).await
    }

    pub async fn handle_stream(&self, stream: TcpStream) -> Result<(), PairingError> {
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::new(reader);
        let line = read_bounded_line(&mut reader, PAIRING_IO_TIMEOUT).await?;
        if let Ok(PairingRequest::Probe { protocol_version }) = from_str::<PairingRequest>(&line) {
            if protocol_version != PROTOCOL_VERSION {
                write_response(
                    &mut writer,
                    &PairingResponse::Error {
                        reason: "unsupported pairing protocol version".to_owned(),
                    },
                )
                .await?;
                return Err(PairingError::Protocol(
                    "unsupported pairing protocol version".to_owned(),
                ));
            }
            write_response(
                &mut writer,
                &PairingResponse::Identity {
                    protocol_version: PROTOCOL_VERSION,
                    device_id: self.identity.device_id(),
                    device_name: self.device_name.clone(),
                    public_key: self.identity.public_key(),
                    session_port: self.session_port,
                },
            )
            .await?;
            return Ok(());
        }
        let hello = match from_str::<PairingRequest>(&line) {
            Ok(PairingRequest::Hello {
                protocol_version,
                device_id,
                device_name,
                public_key,
                nonce,
            }) => {
                if protocol_version != PROTOCOL_VERSION
                    || !is_valid_public_key(&public_key)
                    || device_id_for_public_key(&public_key) != device_id
                    || !is_valid_device_name(&device_name)
                {
                    write_response(
                        &mut writer,
                        &PairingResponse::Error {
                            reason: "invalid device identity".to_owned(),
                        },
                    )
                    .await?;
                    return Err(PairingError::IdentityVerification);
                }
                (device_id, device_name, public_key, nonce)
            }
            _ => {
                write_response(
                    &mut writer,
                    &PairingResponse::Error {
                        reason: "expected pairing hello".to_owned(),
                    },
                )
                .await?;
                return Err(PairingError::Protocol("expected pairing hello".to_owned()));
            }
        };

        let mut responder_nonce = [0_u8; 32];
        fill(&mut responder_nonce)?;
        let transcript = PairingTranscript {
            initiator_device_id: hello.0.clone(),
            responder_device_id: self.identity.device_id(),
            initiator_public_key: hello.2,
            responder_public_key: self.identity.public_key(),
            initiator_nonce: hello.3,
            responder_nonce,
        };
        let session_id = uuid::Uuid::new_v4().to_string();
        let candidate = PairingCandidate {
            session_id: session_id.clone(),
            device_id: hello.0.clone(),
            device_name: hello.1.clone(),
            public_key: hello.2,
            comparison_code: transcript.comparison_code(),
        };
        write_response(
            &mut writer,
            &PairingResponse::Challenge {
                session_id: session_id.clone(),
                protocol_version: PROTOCOL_VERSION,
                device_id: self.identity.device_id(),
                device_name: self.device_name.clone(),
                public_key: self.identity.public_key(),
                nonce: responder_nonce,
                signature: transcript.sign(&self.identity).to_vec(),
                comparison_code: candidate.comparison_code.clone(),
            },
        )
        .await?;

        let confirm_line = read_bounded_line(&mut reader, PAIRING_APPROVAL_TIMEOUT).await?;
        let confirmed = match from_str::<PairingRequest>(&confirm_line) {
            Ok(PairingRequest::Confirm {
                session_id: received_session,
                code,
                accepted,
                signature,
            }) => {
                let signature_valid =
                    <[u8; 64]>::try_from(signature.as_slice())
                        .ok()
                        .is_some_and(|sig| {
                            verify_pairing_confirm_signature(
                                &transcript,
                                &candidate.public_key,
                                &received_session,
                                accepted,
                                &sig,
                            )
                        });
                received_session == session_id
                    && accepted
                    && code == candidate.comparison_code
                    && signature_valid
            }
            _ => false,
        };
        let approved = if confirmed {
            let approval = Arc::clone(&self.approval);
            let candidate_for_approval = candidate.clone();
            tokio::task::spawn_blocking(move || approval.approve(&candidate_for_approval))
                .await
                .map_err(|error| PairingError::Protocol(format!("approval task failed: {error}")))?
        } else {
            false
        };
        if approved {
            self.trust_store.add(TrustedDevice {
                device_id: candidate.device_id.clone(),
                device_name: candidate.device_name.clone(),
                public_key: candidate.public_key,
            })?;
        }
        write_response(
            &mut writer,
            &PairingResponse::Result {
                accepted: approved,
                reason: if approved {
                    "paired".to_owned()
                } else {
                    "pairing was not approved by both devices".to_owned()
                },
                signature: transcript
                    .sign_result(&self.identity, &session_id, approved)
                    .to_vec(),
            },
        )
        .await?;
        Ok(())
    }
}

pub async fn probe(address: SocketAddr) -> Result<PeerIdentity, PairingError> {
    let mut stream = timeout(PAIRING_CONNECT_TIMEOUT, TcpStream::connect(address))
        .await
        .map_err(|_| PairingError::Protocol("pairing probe connect timed out".to_owned()))??;
    write_request(
        &mut stream,
        &PairingRequest::Probe {
            protocol_version: PROTOCOL_VERSION,
        },
    )
    .await?;
    let mut reader = BufReader::new(stream);
    let line = read_bounded_line(&mut reader, PAIRING_IO_TIMEOUT).await?;
    match from_str::<PairingResponse>(&line) {
        Ok(PairingResponse::Identity {
            protocol_version,
            device_id,
            device_name,
            public_key,
            session_port,
        }) if protocol_version == PROTOCOL_VERSION
            && is_valid_public_key(&public_key)
            && device_id_for_public_key(&public_key) == device_id
            && is_valid_device_name(&device_name)
            && session_port != 0 =>
        {
            Ok(PeerIdentity {
                device_id,
                device_name,
                public_key,
                session_port,
            })
        }
        _ => Err(PairingError::IdentityVerification),
    }
}

pub async fn pair_once(
    address: SocketAddr,
    identity: &DeviceIdentity,
    device_name: &str,
    expected_device_id: &str,
    expected_public_key: [u8; 32],
    trust_store: &TrustStore,
    approval: Arc<dyn PairingApproval>,
) -> Result<bool, PairingError> {
    if !is_valid_public_key(&expected_public_key)
        || device_id_for_public_key(&expected_public_key) != expected_device_id
    {
        return Err(PairingError::IdentityVerification);
    }
    let mut stream = timeout(PAIRING_CONNECT_TIMEOUT, TcpStream::connect(address))
        .await
        .map_err(|_| PairingError::Protocol("pairing connect timed out".to_owned()))??;
    let mut initiator_nonce = [0_u8; 32];
    fill(&mut initiator_nonce)?;
    write_request(
        &mut stream,
        &PairingRequest::Hello {
            protocol_version: PROTOCOL_VERSION,
            device_id: identity.device_id(),
            device_name: device_name.to_owned(),
            public_key: identity.public_key(),
            nonce: initiator_nonce,
        },
    )
    .await?;
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let line = read_bounded_line(&mut reader, PAIRING_IO_TIMEOUT).await?;
    let (session_id, candidate, transcript) = match from_str::<PairingResponse>(&line) {
        Ok(PairingResponse::Challenge {
            session_id,
            protocol_version,
            device_id,
            device_name,
            public_key,
            nonce,
            signature,
            comparison_code,
        }) => {
            if protocol_version != PROTOCOL_VERSION
                || session_id.trim().is_empty()
                || session_id.len() > 128
                || !is_valid_device_name(&device_name)
                || device_id != expected_device_id
                || public_key != expected_public_key
            {
                return Err(PairingError::IdentityVerification);
            }
            let transcript = PairingTranscript::new(
                identity,
                public_key,
                device_id.clone(),
                initiator_nonce,
                nonce,
            );
            let signature: [u8; 64] = signature
                .try_into()
                .map_err(|_| PairingError::IdentityVerification)?;
            if !verify_pairing_signature(&transcript, &public_key, &signature)
                || transcript.comparison_code() != comparison_code
            {
                return Err(PairingError::IdentityVerification);
            }
            let candidate = PairingCandidate {
                session_id: session_id.clone(),
                device_id,
                device_name,
                public_key,
                comparison_code,
            };
            (session_id, candidate, transcript)
        }
        _ => {
            return Err(PairingError::Protocol(
                "expected pairing challenge".to_owned(),
            ));
        }
    };
    let candidate_for_approval = candidate.clone();
    let local_accepted =
        tokio::task::spawn_blocking(move || approval.approve(&candidate_for_approval))
            .await
            .map_err(|error| PairingError::Protocol(format!("approval task failed: {error}")))?;
    let confirm_signature = transcript
        .sign_confirm(identity, &session_id, local_accepted)
        .to_vec();
    write_request(
        &mut writer,
        &PairingRequest::Confirm {
            session_id: session_id.clone(),
            code: candidate.comparison_code.clone(),
            accepted: local_accepted,
            signature: confirm_signature,
        },
    )
    .await?;
    if !local_accepted {
        let _ = read_bounded_line(&mut reader, PAIRING_IO_TIMEOUT).await;
        return Ok(false);
    }
    let result_line = read_bounded_line(&mut reader, PAIRING_APPROVAL_TIMEOUT).await?;
    match from_str::<PairingResponse>(&result_line) {
        Ok(PairingResponse::Result {
            accepted: remote_accepted,
            signature,
            ..
        }) => {
            let signature: [u8; 64] = signature
                .try_into()
                .map_err(|_| PairingError::IdentityVerification)?;
            if !verify_pairing_result_signature(
                &transcript,
                &candidate.public_key,
                &session_id,
                remote_accepted,
                &signature,
            ) {
                return Err(PairingError::IdentityVerification);
            }
            if local_accepted && remote_accepted {
                trust_store.add(TrustedDevice {
                    device_id: candidate.device_id,
                    device_name: candidate.device_name,
                    public_key: candidate.public_key,
                })?;
                Ok(true)
            } else {
                Ok(false)
            }
        }
        _ => Err(PairingError::Protocol("expected pairing result".to_owned())),
    }
}

fn is_valid_device_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty() && trimmed.len() <= 63 && !trimmed.chars().any(char::is_control)
}

async fn read_bounded_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    limit: Duration,
) -> Result<String, PairingError> {
    let mut bytes = Vec::new();
    timeout(limit, async {
        reader
            .take((MAX_PAIRING_LINE_BYTES + 1) as u64)
            .read_until(b'\n', &mut bytes)
            .await
    })
    .await
    .map_err(|_| PairingError::Protocol("pairing read timed out".to_owned()))??;
    if bytes.is_empty() {
        return Err(PairingError::Protocol(
            "pairing connection closed unexpectedly".to_owned(),
        ));
    }
    if bytes.len() > MAX_PAIRING_LINE_BYTES || *bytes.last().unwrap_or(&0) != b'\n' {
        return Err(PairingError::Protocol(
            "pairing message exceeds size limit".to_owned(),
        ));
    }
    String::from_utf8(bytes)
        .map_err(|_| PairingError::Protocol("pairing message is not valid UTF-8".to_owned()))
}

async fn write_request<W: AsyncWrite + Unpin>(
    stream: &mut W,
    request: &PairingRequest,
) -> Result<(), PairingError> {
    let mut data =
        serde_json::to_vec(request).map_err(|error| PairingError::Protocol(error.to_string()))?;
    if data.len() >= MAX_PAIRING_LINE_BYTES {
        return Err(PairingError::Protocol(
            "pairing request exceeds size limit".to_owned(),
        ));
    }
    data.push(b'\n');
    timeout(PAIRING_IO_TIMEOUT, async {
        stream.write_all(&data).await?;
        stream.flush().await
    })
    .await
    .map_err(|_| PairingError::Protocol("pairing write timed out".to_owned()))??;
    Ok(())
}

async fn write_response(
    writer: &mut tokio::net::tcp::OwnedWriteHalf,
    response: &PairingResponse,
) -> Result<(), PairingError> {
    let mut data =
        serde_json::to_vec(response).map_err(|error| PairingError::Protocol(error.to_string()))?;
    if data.len() >= MAX_PAIRING_LINE_BYTES {
        return Err(PairingError::Protocol(
            "pairing response exceeds size limit".to_owned(),
        ));
    }
    data.push(b'\n');
    timeout(PAIRING_IO_TIMEOUT, async {
        writer.write_all(&data).await?;
        writer.flush().await
    })
    .await
    .map_err(|_| PairingError::Protocol("pairing write timed out".to_owned()))??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Approve;

    impl PairingApproval for Approve {
        fn approve(&self, _candidate: &PairingCandidate) -> bool {
            true
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pairing_requires_both_approvals_and_persists_trust() {
        let first = DeviceIdentity::from_secret_bytes([11; 32]);
        let second = DeviceIdentity::from_secret_bytes([12; 32]);
        let path =
            std::env::temp_dir().join(format!("freesync-pairing-test-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let initiator_path = std::env::temp_dir().join(format!(
            "freesync-pairing-initiator-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&initiator_path);
        let initiator_store = TrustStore::new(initiator_path.clone());
        let trust_store = TrustStore::new(path.clone());
        let server = PairingServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            second.clone(),
            "Second device".to_owned(),
            trust_store,
            Arc::new(Approve),
            24801,
        )
        .await
        .unwrap();
        let address = server.local_addr().unwrap();
        let server_task = tokio::spawn(async move { server.accept_once().await });

        let paired = pair_once(
            address,
            &first,
            "First device",
            &second.device_id(),
            second.public_key(),
            &initiator_store,
            Arc::new(Approve),
        )
        .await
        .unwrap();
        assert!(paired);
        server_task.await.unwrap().unwrap();

        let store = TrustStore::new(path.clone());
        assert!(
            store
                .is_trusted(&first.device_id(), &first.public_key())
                .unwrap()
        );
        assert!(
            initiator_store
                .is_trusted(&second.device_id(), &second.public_key())
                .unwrap()
        );
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(initiator_path);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pairing_is_rejected_when_responder_does_not_approve() {
        let first = DeviceIdentity::from_secret_bytes([21; 32]);
        let second = DeviceIdentity::from_secret_bytes([22; 32]);
        let path = std::env::temp_dir().join(format!(
            "freesync-pairing-reject-test-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let initiator_path = std::env::temp_dir().join(format!(
            "freesync-pairing-reject-initiator-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&initiator_path);
        let initiator_store = TrustStore::new(initiator_path.clone());
        let server = PairingServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            second.clone(),
            "Second device".to_owned(),
            TrustStore::new(path.clone()),
            Arc::new(RejectAllApproval),
            24801,
        )
        .await
        .unwrap();
        let address = server.local_addr().unwrap();
        let server_task = tokio::spawn(async move { server.accept_once().await });
        let paired = pair_once(
            address,
            &first,
            "First device",
            &second.device_id(),
            second.public_key(),
            &initiator_store,
            Arc::new(Approve),
        )
        .await
        .unwrap();
        assert!(!paired);
        server_task.await.unwrap().unwrap();
        assert!(
            !TrustStore::new(path.clone())
                .is_trusted(&first.device_id(), &first.public_key())
                .unwrap()
        );
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(initiator_path);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn pairing_rejects_a_pinned_key_mismatch_before_trust() {
        let first = DeviceIdentity::from_secret_bytes([31; 32]);
        let second = DeviceIdentity::from_secret_bytes([32; 32]);
        let third = DeviceIdentity::from_secret_bytes([33; 32]);
        let path = std::env::temp_dir().join(format!(
            "freesync-pairing-pinned-key-test-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let server = PairingServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            second.clone(),
            "Second device".to_owned(),
            TrustStore::new(path.clone()),
            Arc::new(Approve),
            24801,
        )
        .await
        .unwrap();
        let address = server.local_addr().unwrap();
        let server_task = tokio::spawn(async move { server.accept_once().await });

        // Connect expecting `third`, while `second` answers the Challenge.
        let result = pair_once(
            address,
            &first,
            "First device",
            &third.device_id(),
            third.public_key(),
            &TrustStore::new(path.clone()),
            Arc::new(Approve),
        )
        .await;
        assert!(matches!(result, Err(PairingError::IdentityVerification)));
        let _ = server_task.await;
        assert!(TrustStore::new(path.clone()).load().unwrap().is_empty());
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn local_initiator_rejection_cannot_be_overridden_by_malicious_server() {
        let first = DeviceIdentity::from_secret_bytes([41; 32]);
        let second = DeviceIdentity::from_secret_bytes([42; 32]);
        let initiator_path = std::env::temp_dir().join(format!(
            "freesync-pairing-local-reject-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&initiator_path);
        let initiator_store = TrustStore::new(initiator_path.clone());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let second_clone = second.clone();
        let malicious_server = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut reader = BufReader::new(reader);
            let line = read_bounded_line(&mut reader, PAIRING_IO_TIMEOUT)
                .await
                .unwrap();
            let PairingRequest::Hello {
                device_id,
                public_key,
                nonce,
                ..
            } = from_str::<PairingRequest>(&line).unwrap()
            else {
                panic!("expected Hello");
            };
            let responder_nonce = [77u8; 32];
            let transcript = PairingTranscript {
                initiator_device_id: device_id,
                responder_device_id: second_clone.device_id(),
                initiator_public_key: public_key,
                responder_public_key: second_clone.public_key(),
                initiator_nonce: nonce,
                responder_nonce,
            };
            let session_id = "malicious-session".to_owned();
            write_response(
                &mut writer,
                &PairingResponse::Challenge {
                    session_id: session_id.clone(),
                    protocol_version: PROTOCOL_VERSION,
                    device_id: second_clone.device_id(),
                    device_name: "Evil".to_owned(),
                    public_key: second_clone.public_key(),
                    nonce: responder_nonce,
                    signature: transcript.sign(&second_clone).to_vec(),
                    comparison_code: transcript.comparison_code(),
                },
            )
            .await
            .unwrap();
            let _ = read_bounded_line(&mut reader, PAIRING_IO_TIMEOUT).await;
            let _ = write_response(
                &mut writer,
                &PairingResponse::Result {
                    accepted: true,
                    reason: "forced".to_owned(),
                    signature: transcript
                        .sign_result(&second_clone, &session_id, true)
                        .to_vec(),
                },
            )
            .await;
        });

        let paired = pair_once(
            address,
            &first,
            "First device",
            &second.device_id(),
            second.public_key(),
            &initiator_store,
            Arc::new(RejectAllApproval),
        )
        .await
        .unwrap();
        assert!(!paired);
        assert!(initiator_store.load().unwrap().is_empty());
        let _ = malicious_server.await;
        let _ = std::fs::remove_file(initiator_path);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn server_rejects_confirm_without_initiator_signature() {
        let victim = DeviceIdentity::from_secret_bytes([51; 32]);
        let responder = DeviceIdentity::from_secret_bytes([52; 32]);
        let path = std::env::temp_dir().join(format!(
            "freesync-pairing-forged-confirm-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let server = PairingServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            responder,
            "Responder".to_owned(),
            TrustStore::new(path.clone()),
            Arc::new(Approve),
            24801,
        )
        .await
        .unwrap();
        let address = server.local_addr().unwrap();
        let server_task = tokio::spawn(async move { server.accept_once().await });

        let mut stream = TcpStream::connect(address).await.unwrap();
        write_request(
            &mut stream,
            &PairingRequest::Hello {
                protocol_version: PROTOCOL_VERSION,
                device_id: victim.device_id(),
                device_name: "Spoofed".to_owned(),
                public_key: victim.public_key(),
                nonce: [99u8; 32],
            },
        )
        .await
        .unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut reader = BufReader::new(reader);
        let line = read_bounded_line(&mut reader, PAIRING_IO_TIMEOUT)
            .await
            .unwrap();
        let PairingResponse::Challenge {
            session_id,
            comparison_code,
            ..
        } = from_str::<PairingResponse>(&line).unwrap()
        else {
            panic!("expected Challenge");
        };
        write_request(
            &mut writer,
            &PairingRequest::Confirm {
                session_id,
                code: comparison_code,
                accepted: true,
                signature: vec![0u8; 64],
            },
        )
        .await
        .unwrap();
        let res_line = read_bounded_line(&mut reader, PAIRING_IO_TIMEOUT)
            .await
            .unwrap();
        assert!(matches!(
            from_str::<PairingResponse>(&res_line),
            Ok(PairingResponse::Result {
                accepted: false,
                ..
            })
        ));
        server_task.await.unwrap().unwrap();
        assert!(TrustStore::new(path.clone()).load().unwrap().is_empty());
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn oversized_pairing_line_is_rejected() {
        let responder = DeviceIdentity::from_secret_bytes([61; 32]);
        let path = std::env::temp_dir().join(format!(
            "freesync-pairing-oversized-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let server = PairingServer::bind(
            "127.0.0.1:0".parse().unwrap(),
            responder,
            "Responder".to_owned(),
            TrustStore::new(path.clone()),
            Arc::new(Approve),
            24801,
        )
        .await
        .unwrap();
        let address = server.local_addr().unwrap();
        let server_task = tokio::spawn(async move { server.accept_once().await });

        let mut stream = TcpStream::connect(address).await.unwrap();
        let garbage = vec![b'x'; MAX_PAIRING_LINE_BYTES + 128];
        let _ = stream.write_all(&garbage).await;
        let result = server_task.await.unwrap();
        assert!(matches!(result, Err(PairingError::Protocol(_))));
        let _ = std::fs::remove_file(path);
    }
}
