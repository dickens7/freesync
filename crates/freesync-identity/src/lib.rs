use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;

use ed25519_dalek::pkcs8::EncodePrivateKey;
use ed25519_dalek::{Signature, Signer, SigningKey, VerifyingKey};
use freesync_config::{config_path, write_private_atomic};
use getrandom::fill;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

const IDENTITY_FILE_NAME: &str = "identity.json";
const TRUSTED_DEVICES_FILE_NAME: &str = "trusted-devices.json";
const PAIRING_DOMAIN: &[u8] = b"FreeSync pairing transcript v1";
const PAIRING_CONFIRM_DOMAIN: &[u8] = b"FreeSync pairing confirm v1";
const PAIRING_RESULT_DOMAIN: &[u8] = b"FreeSync pairing result v1";

static TRUST_STORE_LOCK: Mutex<()> = Mutex::new(());
static IDENTITY_STORE_LOCK: Mutex<()> = Mutex::new(());

#[derive(Debug, Error)]
pub enum IdentityError {
    #[error("identity IO failed: {0}")]
    Io(#[from] io::Error),

    #[error("identity data is invalid: {0}")]
    Invalid(String),

    #[error("identity serialization failed: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("random source failed: {0}")]
    Random(#[from] getrandom::Error),
}

#[derive(Clone)]
pub struct DeviceIdentity {
    signing_key: SigningKey,
}

impl DeviceIdentity {
    pub fn generate() -> Result<Self, IdentityError> {
        let mut secret = [0_u8; 32];
        fill(&mut secret)?;
        Ok(Self::from_secret_bytes(secret))
    }

    pub fn from_secret_bytes(secret: [u8; 32]) -> Self {
        Self {
            signing_key: SigningKey::from_bytes(&secret),
        }
    }

    pub fn secret_bytes(&self) -> [u8; 32] {
        self.signing_key.to_bytes()
    }

    pub fn pkcs8_der(&self) -> Result<Vec<u8>, IdentityError> {
        self.signing_key
            .to_pkcs8_der()
            .map(|document| document.as_bytes().to_vec())
            .map_err(|error| IdentityError::Invalid(format!("PKCS#8 encoding failed: {error}")))
    }

    pub fn public_key(&self) -> [u8; 32] {
        self.signing_key.verifying_key().to_bytes()
    }

    pub fn device_id(&self) -> String {
        device_id_for_public_key(&self.public_key())
    }

    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.signing_key.sign(message).to_bytes()
    }
}

pub fn device_id_for_public_key(public_key: &[u8; 32]) -> String {
    let digest = Sha256::digest(public_key);
    hex::encode(&digest[..16])
}

pub fn is_valid_public_key(public_key: &[u8; 32]) -> bool {
    VerifyingKey::from_bytes(public_key).is_ok_and(|key| !key.is_weak())
}

pub fn verify_signature(public_key: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
    let Ok(verifying_key) = VerifyingKey::from_bytes(public_key) else {
        return false;
    };
    if verifying_key.is_weak() {
        return false;
    }
    verifying_key
        .verify_strict(message, &Signature::from_bytes(signature))
        .is_ok()
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
struct IdentityFile {
    secret_key: [u8; 32],
}

impl std::fmt::Debug for IdentityFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IdentityFile")
            .field("secret_key", &"<redacted>")
            .finish()
    }
}

pub struct IdentityStore {
    path: PathBuf,
}

impl IdentityStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn default_path() -> Result<PathBuf, IdentityError> {
        Ok(config_path()?.with_file_name(IDENTITY_FILE_NAME))
    }

    pub fn load_or_create(&self) -> Result<DeviceIdentity, IdentityError> {
        let _guard = IDENTITY_STORE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match fs::read(&self.path) {
            Ok(data) => {
                let file: IdentityFile = serde_json::from_slice(&data)?;
                return Ok(DeviceIdentity::from_secret_bytes(file.secret_key));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        let identity = DeviceIdentity::generate()?;
        let data = serde_json::to_vec_pretty(&IdentityFile {
            secret_key: identity.secret_bytes(),
        })?;
        write_private_atomic(&self.path, &data)?;
        Ok(identity)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrustedDevice {
    pub device_id: String,
    pub device_name: String,
    pub public_key: [u8; 32],
}

pub struct TrustStore {
    path: PathBuf,
}

impl TrustStore {
    pub fn default_path() -> Result<PathBuf, IdentityError> {
        Ok(config_path()?.with_file_name(TRUSTED_DEVICES_FILE_NAME))
    }

    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn load(&self) -> Result<Vec<TrustedDevice>, IdentityError> {
        let _guard = TRUST_STORE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.load_unlocked()
    }

    fn load_unlocked(&self) -> Result<Vec<TrustedDevice>, IdentityError> {
        match fs::read(&self.path) {
            Ok(data) => Ok(serde_json::from_slice(&data)?),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error.into()),
        }
    }

    pub fn is_trusted(
        &self,
        device_id: &str,
        public_key: &[u8; 32],
    ) -> Result<bool, IdentityError> {
        if !is_valid_public_key(public_key) {
            return Ok(false);
        }
        Ok(self
            .load()?
            .iter()
            .any(|device| device.device_id == device_id && device.public_key == *public_key))
    }

    pub fn add(&self, device: TrustedDevice) -> Result<(), IdentityError> {
        if !is_valid_public_key(&device.public_key)
            || device_id_for_public_key(&device.public_key) != device.device_id
        {
            return Err(IdentityError::Invalid(
                "trusted device public key is invalid".to_owned(),
            ));
        }
        let _guard = TRUST_STORE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut devices = self.load_unlocked()?;
        devices.retain(|item| item.device_id != device.device_id);
        devices.push(device);
        let data = serde_json::to_vec_pretty(&devices)?;
        write_private_atomic(&self.path, &data)?;
        Ok(())
    }

    pub fn remove(&self, device_id: &str) -> Result<(), IdentityError> {
        let _guard = TRUST_STORE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let devices: Vec<_> = self
            .load_unlocked()?
            .into_iter()
            .filter(|device| device.device_id != device_id)
            .collect();
        let data = serde_json::to_vec_pretty(&devices)?;
        write_private_atomic(&self.path, &data)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PairingTranscript {
    pub initiator_device_id: String,
    pub responder_device_id: String,
    pub initiator_public_key: [u8; 32],
    pub responder_public_key: [u8; 32],
    pub initiator_nonce: [u8; 32],
    pub responder_nonce: [u8; 32],
}

impl PairingTranscript {
    pub fn new(
        initiator: &DeviceIdentity,
        responder_public_key: [u8; 32],
        responder_device_id: String,
        initiator_nonce: [u8; 32],
        responder_nonce: [u8; 32],
    ) -> Self {
        Self {
            initiator_device_id: initiator.device_id(),
            responder_device_id,
            initiator_public_key: initiator.public_key(),
            responder_public_key,
            initiator_nonce,
            responder_nonce,
        }
    }

    pub fn comparison_code(&self) -> String {
        let digest = Sha256::digest(self.signing_payload());
        let value = u32::from_be_bytes([digest[0], digest[1], digest[2], digest[3]]) % 1_000_000;
        format!("{value:06}")
    }

    pub fn signing_payload(&self) -> Vec<u8> {
        let mut payload = PAIRING_DOMAIN.to_vec();
        payload.extend_from_slice(self.initiator_device_id.as_bytes());
        payload.push(0);
        payload.extend_from_slice(self.responder_device_id.as_bytes());
        payload.push(0);
        payload.extend_from_slice(&self.initiator_public_key);
        payload.extend_from_slice(&self.responder_public_key);
        payload.extend_from_slice(&self.initiator_nonce);
        payload.extend_from_slice(&self.responder_nonce);
        payload
    }

    pub fn confirm_payload(&self, session_id: &str, accepted: bool) -> Vec<u8> {
        let mut payload = PAIRING_CONFIRM_DOMAIN.to_vec();
        payload.push(0);
        payload.extend_from_slice(session_id.as_bytes());
        payload.push(0);
        payload.push(u8::from(accepted));
        payload.extend_from_slice(&self.signing_payload());
        payload
    }

    pub fn result_payload(&self, session_id: &str, accepted: bool) -> Vec<u8> {
        let mut payload = PAIRING_RESULT_DOMAIN.to_vec();
        payload.push(0);
        payload.extend_from_slice(session_id.as_bytes());
        payload.push(0);
        payload.push(u8::from(accepted));
        payload.extend_from_slice(&self.signing_payload());
        payload
    }

    pub fn sign(&self, identity: &DeviceIdentity) -> [u8; 64] {
        identity.sign(&self.signing_payload())
    }

    pub fn sign_confirm(
        &self,
        identity: &DeviceIdentity,
        session_id: &str,
        accepted: bool,
    ) -> [u8; 64] {
        identity.sign(&self.confirm_payload(session_id, accepted))
    }

    pub fn sign_result(
        &self,
        identity: &DeviceIdentity,
        session_id: &str,
        accepted: bool,
    ) -> [u8; 64] {
        identity.sign(&self.result_payload(session_id, accepted))
    }
}

pub fn verify_pairing_signature(
    transcript: &PairingTranscript,
    public_key: &[u8; 32],
    signature: &[u8; 64],
) -> bool {
    verify_signature(public_key, &transcript.signing_payload(), signature)
}

pub fn verify_pairing_confirm_signature(
    transcript: &PairingTranscript,
    public_key: &[u8; 32],
    session_id: &str,
    accepted: bool,
    signature: &[u8; 64],
) -> bool {
    verify_signature(
        public_key,
        &transcript.confirm_payload(session_id, accepted),
        signature,
    )
}

pub fn verify_pairing_result_signature(
    transcript: &PairingTranscript,
    public_key: &[u8; 32],
    session_id: &str,
    accepted: bool,
    signature: &[u8; 64],
) -> bool {
    verify_signature(
        public_key,
        &transcript.result_payload(session_id, accepted),
        signature,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_signatures_verify_only_with_matching_key() {
        let first = DeviceIdentity::from_secret_bytes([1; 32]);
        let second = DeviceIdentity::from_secret_bytes([2; 32]);
        let message = b"freesync";
        let signature = first.sign(message);

        assert!(verify_signature(&first.public_key(), message, &signature));
        assert!(!verify_signature(&second.public_key(), message, &signature));
    }

    #[test]
    fn pairing_code_and_signature_bind_the_full_transcript() {
        let initiator = DeviceIdentity::from_secret_bytes([3; 32]);
        let responder = DeviceIdentity::from_secret_bytes([4; 32]);
        let transcript = PairingTranscript::new(
            &initiator,
            responder.public_key(),
            responder.device_id(),
            [5; 32],
            [6; 32],
        );
        let signature = transcript.sign(&responder);
        assert_eq!(transcript.comparison_code().len(), 6);
        assert!(verify_pairing_signature(
            &transcript,
            &responder.public_key(),
            &signature
        ));

        let changed = PairingTranscript {
            responder_nonce: [7; 32],
            ..transcript
        };
        assert!(!verify_pairing_signature(
            &changed,
            &responder.public_key(),
            &signature
        ));
    }

    #[test]
    fn device_id_is_derived_from_public_key() {
        let identity = DeviceIdentity::from_secret_bytes([8; 32]);
        assert_eq!(
            identity.device_id(),
            device_id_for_public_key(&identity.public_key())
        );
    }

    #[test]
    fn weak_ed25519_public_key_is_rejected() {
        // The identity point (0, 1) encoded in Ed25519 compressed Edwards Y form
        // is a small-order weak public key.
        let mut weak_key = [0u8; 32];
        weak_key[0] = 1;
        assert!(!is_valid_public_key(&weak_key));
        assert!(!verify_signature(&weak_key, b"msg", &[0u8; 64]));
    }

    #[test]
    fn pairing_confirm_and_result_signatures_are_domain_separated() {
        let initiator = DeviceIdentity::from_secret_bytes([9; 32]);
        let responder = DeviceIdentity::from_secret_bytes([10; 32]);
        let transcript = PairingTranscript::new(
            &initiator,
            responder.public_key(),
            responder.device_id(),
            [11; 32],
            [12; 32],
        );
        let challenge_sig = transcript.sign(&responder);
        let confirm_sig = transcript.sign_confirm(&initiator, "sess-1", true);
        let result_sig = transcript.sign_result(&responder, "sess-1", true);

        assert!(verify_pairing_confirm_signature(
            &transcript,
            &initiator.public_key(),
            "sess-1",
            true,
            &confirm_sig
        ));
        assert!(!verify_pairing_confirm_signature(
            &transcript,
            &initiator.public_key(),
            "sess-1",
            false,
            &confirm_sig
        ));
        assert!(verify_pairing_result_signature(
            &transcript,
            &responder.public_key(),
            "sess-1",
            true,
            &result_sig
        ));
        // Challenge signature cannot be replayed as a Result signature.
        assert!(!verify_pairing_result_signature(
            &transcript,
            &responder.public_key(),
            "sess-1",
            true,
            &challenge_sig
        ));
        assert!(!verify_pairing_result_signature(
            &transcript,
            &responder.public_key(),
            "sess-1",
            false,
            &result_sig
        ));
    }
}
