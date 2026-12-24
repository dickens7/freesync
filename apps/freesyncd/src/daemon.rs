use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::hash::{Hash, Hasher};
use std::io::{self, Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use freesync_config::{load_or_create, log_dir};
use freesync_core::FreeSyncCore;
use freesync_diagnostics::init_file_logging;
use freesync_discovery::{
    DeviceAdvertisement, DiscoveredDevice, DiscoveryService, parse_resolved_service,
    session_socket_addresses, socket_addresses,
};
use freesync_identity::{IdentityStore, TrustStore};
use freesync_ipc::service::DaemonLease;
use freesync_ipc::{
    Endpoint, MAX_IPC_LINE_BYTES, PROTOCOL_VERSION, Request, Response, RuntimeInfo,
};
use freesync_pairing::probe;
use freesync_pairing::{PairingApproval, PairingCandidate, PairingServer, pair_once};
use freesync_platform::{
    ClipboardContent, ClipboardFile, InputEvent, KeyEvent, MouseButton, MouseButtonEvent,
    MouseMoveEvent, PlatformServices,
};
use freesync_protocol::{
    BusinessMessage, ClipboardData, ClipboardFilePreview, ClipboardMessage, ClipboardOfferInfo,
    ClipboardOfferKind, ControlMessage, DiscoveredDevice as IpcDevice, FileMessage, FileOfferInfo,
    InputMessage, MouseButtonMessage, PendingPairing, ScreenLayout, SessionInfo, TransferDirection,
};
use freesync_session::{
    Channel, Session, SessionFrame, accept_with_config as accept_session_with_config,
    build_server_config, connect as connect_session,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::signal;
use tokio::sync::{Semaphore, mpsc};
use tracing::{info, warn};

const TRANSFER_CHUNK_SIZE: usize = 1024 * 1024;
const MAX_INCOMING_FILES: usize = 64;
const MAX_CONCURRENT_PAIRING_HANDLERS: usize = 16;
const MAX_CONCURRENT_SESSION_HANDSHAKES: usize = 32;

struct IncomingFile {
    transfer_id: String,
    retained: bool,
    path: PathBuf,
    temporary_path: PathBuf,
    total_size: u64,
    received_size: u64,
    file: Option<File>,
    offer_id: Option<String>,
    file_index: u32,
    file_count: u32,
    paste_after: bool,
    image: Option<IncomingImage>,
}

impl IncomingFile {
    fn clipboard_offer_id(&self) -> Option<&str> {
        self.offer_id
            .as_deref()
            .or_else(|| self.image.as_ref().map(|image| image.content_id.as_str()))
    }
}

struct IncomingImage {
    content_id: String,
    mime_type: String,
}

struct DiscoveryRegistry {
    own_device_id: String,
    devices: Mutex<HashMap<String, DiscoveredDevice>>,
}

impl DiscoveryRegistry {
    fn new(own_device_id: String) -> Self {
        Self {
            own_device_id,
            devices: Mutex::new(HashMap::new()),
        }
    }

    fn update(&self, device: DiscoveredDevice) {
        if device.device_id != self.own_device_id {
            self.devices
                .lock()
                .expect("discovery registry mutex poisoned")
                .insert(device.device_id.clone(), device);
        }
    }

    fn update_if_absent(&self, device: DiscoveredDevice) {
        if device.device_id != self.own_device_id {
            self.devices
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .entry(device.device_id.clone())
                .or_insert(device);
        }
    }

    fn remove(&self, instance_name: &str) {
        self.devices
            .lock()
            .expect("discovery registry mutex poisoned")
            .retain(|_, device| device.instance_name != instance_name);
    }

    fn get(&self, device_id: &str) -> Option<DiscoveredDevice> {
        self.devices
            .lock()
            .expect("discovery registry mutex poisoned")
            .get(device_id)
            .cloned()
    }

    fn all(
        &self,
        trust_store: &TrustStore,
    ) -> Result<Vec<IpcDevice>, freesync_identity::IdentityError> {
        let devices = self
            .devices
            .lock()
            .expect("discovery registry mutex poisoned")
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut result = devices
            .into_iter()
            .map(|device| {
                Ok(IpcDevice {
                    instance_name: device.instance_name,
                    device_id: device.device_id.clone(),
                    device_name: device.device_name,
                    public_key: device.public_key,
                    addresses: device
                        .addresses
                        .into_iter()
                        .map(|address| address.to_string())
                        .collect(),
                    port: device.port,
                    session_port: device.session_port,
                    trusted: trust_store.is_trusted(&device.device_id, &device.public_key)?,
                })
            })
            .collect::<Result<Vec<_>, freesync_identity::IdentityError>>()?;
        result.sort_by(|left, right| left.device_name.cmp(&right.device_name));
        Ok(result)
    }
}

struct PendingDecision {
    candidate: PairingCandidate,
    decision: Option<bool>,
}

struct ApprovalBroker {
    pending: Mutex<HashMap<String, PendingDecision>>,
    changed: Condvar,
}

struct SessionRegistry {
    sessions: Mutex<HashMap<String, SessionEntry>>,
    connecting: Mutex<HashSet<String>>,
    paused: AtomicBool,
}

struct ConnectionAttempt {
    registry: Arc<SessionRegistry>,
    device_id: String,
}

impl Drop for ConnectionAttempt {
    fn drop(&mut self) {
        self.registry
            .connecting
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.device_id);
    }
}

struct SessionEntry {
    // Removing a revoked session wakes the task even if its input queue is held elsewhere.
    _lifetime: tokio::sync::oneshot::Sender<()>,
    info: SessionInfo,
    commands: mpsc::Sender<SessionCommand>,
}

#[derive(Debug)]
enum SessionCommand {
    ClipboardOffer {
        offer_id: String,
        kind: ClipboardOfferKind,
    },
    RequestClipboardOffer {
        offer_id: String,
        paste_after: bool,
    },
    RequestFileOffer {
        offer_id: String,
        paste_after: bool,
    },
    SendFile {
        path: PathBuf,
        total_bytes: u64,
        accepted: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    CancelTransfer {
        transfer_id: String,
        direction: TransferDirection,
        accepted: tokio::sync::oneshot::Sender<Result<(), String>>,
    },
    Input(InputMessage),
}

// Keep a source image reference alive while another copy replaces its preview.
struct LocalContent(ClipboardContent);

impl Drop for LocalContent {
    fn drop(&mut self) {
        if let ClipboardContent::ImageFile { path, .. } = &self.0 {
            let _ = std::fs::remove_file(path);
        }
    }
}

struct FileOfferStore {
    local: Mutex<HashMap<String, Vec<ClipboardFile>>>,
    local_clipboard: Mutex<HashMap<String, Arc<LocalContent>>>,
    remote_clipboard: Mutex<RemoteClipboard>,
}

// Offer IDs are chosen by peers. A peer must never replace another session's
// preview, even if both sent the same ID.
#[derive(Default)]
struct RemoteClipboard {
    by_session: HashMap<String, RemoteOffer>,
    shortcut_armed: bool,
    listener: Option<Arc<std::sync::atomic::AtomicBool>>,
}

struct RemoteOffer {
    preview: ClipboardOfferInfo,
    request: Option<PasteRequest>,
    next_preview: Option<ClipboardOfferInfo>,
}

struct PasteRequest {
    paste_after: bool,
    target: Option<u64>,
    revision: Option<isize>,
    superseded: bool,
}

impl PasteRequest {
    fn capture(core: &FreeSyncCore, paste_after: bool) -> Self {
        Self {
            paste_after,
            target: if paste_after {
                core.platform().input.paste_target()
            } else {
                None
            },
            revision: core.clipboard_revision(),
            superseded: false,
        }
    }
}

impl RemoteOffer {
    fn new(preview: ClipboardOfferInfo) -> Self {
        Self {
            preview,
            request: None,
            next_preview: None,
        }
    }
}

impl RemoteClipboard {
    fn shortcut_offer(&self) -> Option<&ClipboardOfferInfo> {
        if !self.shortcut_armed || self.by_session.len() != 1 {
            return None;
        }
        self.by_session.values().next().map(|entry| &entry.preview)
    }

    fn refresh_listener(&self) {
        if let Some(listener) = &self.listener {
            listener.store(
                self.shortcut_offer().is_some(),
                std::sync::atomic::Ordering::Relaxed,
            );
        }
    }

    fn local_copy(&mut self) {
        for entry in self.by_session.values_mut() {
            if let Some(request) = &mut entry.request {
                request.superseded = true;
            }
        }
        self.disarm();
    }

    fn disarm(&mut self) {
        self.shortcut_armed = false;
        self.refresh_listener();
    }
}

fn request_command_for_offer(offer: ClipboardOfferInfo, paste_after: bool) -> SessionCommand {
    match offer.kind {
        ClipboardOfferKind::Files { .. } => SessionCommand::RequestFileOffer {
            offer_id: offer.offer_id,
            paste_after,
        },
        _ => SessionCommand::RequestClipboardOffer {
            offer_id: offer.offer_id,
            paste_after,
        },
    }
}

impl FileOfferStore {
    fn new() -> Self {
        Self {
            local: Mutex::new(HashMap::new()),
            local_clipboard: Mutex::new(HashMap::new()),
            remote_clipboard: Mutex::new(RemoteClipboard::default()),
        }
    }

    fn register_local(&self, files: Vec<ClipboardFile>) -> (String, ClipboardOfferKind) {
        let offer_id = uuid::Uuid::new_v4().to_string();
        let kind = clipboard_offer_kind(&ClipboardContent::Files(files.clone()));
        let mut local = self.local.lock().expect("local file offer mutex poisoned");
        local.clear();
        local.insert(offer_id.clone(), files);
        self.clear_local_clipboard();
        (offer_id, kind)
    }

    fn register_local_clipboard(&self, content: ClipboardContent) -> (String, ClipboardOfferKind) {
        let offer_id = uuid::Uuid::new_v4().to_string();
        let kind = clipboard_offer_kind(&content);
        self.clear_local_offers();
        let mut local = self
            .local_clipboard
            .lock()
            .expect("local clipboard offer mutex poisoned");
        local.clear();
        local.insert(offer_id.clone(), Arc::new(LocalContent(content)));
        (offer_id, kind)
    }

    fn clear_local_offers(&self) {
        self.local
            .lock()
            .expect("local file offer mutex poisoned")
            .clear();
        self.clear_local_clipboard();
    }

    fn clear_local_clipboard(&self) {
        self.local_clipboard
            .lock()
            .expect("local clipboard offer mutex poisoned")
            .clear();
    }

    fn local_files(&self, offer_id: &str) -> Option<Vec<ClipboardFile>> {
        self.local
            .lock()
            .expect("local file offer mutex poisoned")
            .get(offer_id)
            .cloned()
    }

    fn local_clipboard(&self, offer_id: &str) -> Option<Arc<LocalContent>> {
        self.local_clipboard
            .lock()
            .expect("local clipboard offer mutex poisoned")
            .get(offer_id)
            .cloned()
    }

    fn register_remote(
        &self,
        offer_id: String,
        session_id: String,
        device_name: String,
        files: Vec<ClipboardFilePreview>,
    ) {
        self.register_remote_clipboard(ClipboardOfferInfo {
            offer_id,
            session_id,
            device_name,
            kind: ClipboardOfferKind::Files { files },
        });
    }

    fn remote_offers(&self) -> Vec<FileOfferInfo> {
        self.remote_clipboard_offers()
            .into_iter()
            .filter_map(|offer| match offer.kind {
                ClipboardOfferKind::Files { files } => Some(FileOfferInfo {
                    offer_id: offer.offer_id,
                    session_id: offer.session_id,
                    device_name: offer.device_name,
                    files,
                }),
                _ => None,
            })
            .collect()
    }

    fn remote(&self) -> std::sync::MutexGuard<'_, RemoteClipboard> {
        self.remote_clipboard
            .lock()
            .expect("remote clipboard offer mutex poisoned")
    }

    fn remove_remote_session(&self, session_id: &str) {
        let mut remote = self.remote();
        if remote.by_session.remove(session_id).is_some() {
            remote.disarm();
        }
    }

    fn remove_remote_offer(&self, offer_id: &str, session_id: &str) -> Option<PasteRequest> {
        let mut remote = self.remote();
        let entry = remote.by_session.get_mut(session_id)?;
        if entry.preview.offer_id != offer_id {
            return None;
        }
        let request = entry.request.take();
        if let Some(preview) = entry.next_preview.take() {
            *entry = RemoteOffer::new(preview);
            remote.refresh_listener();
        } else {
            remote.by_session.remove(session_id);
            remote.disarm();
        }
        request
    }

    fn register_remote_clipboard(&self, offer: ClipboardOfferInfo) {
        let mut remote = self.remote();
        if let Some(entry) = remote.by_session.get_mut(&offer.session_id)
            && entry.request.is_some()
        {
            // Even an overlapping v5 preview cannot invalidate this paste.
            entry.next_preview = Some(offer);
        } else {
            remote
                .by_session
                .insert(offer.session_id.clone(), RemoteOffer::new(offer));
        }
        remote.shortcut_armed = true;
        remote.refresh_listener();
    }

    fn remote_clipboard_offers(&self) -> Vec<ClipboardOfferInfo> {
        let mut offers = self
            .remote()
            .by_session
            .values()
            .map(|entry| entry.preview.clone())
            .collect::<Vec<_>>();
        offers.sort_by(|left, right| left.offer_id.cmp(&right.offer_id));
        offers
    }

    fn begin_request(&self, session_id: &str, offer_id: &str, request: PasteRequest) -> bool {
        let mut remote = self.remote();
        if request.paste_after && remote.shortcut_offer().is_none() {
            return false;
        }
        let Some(entry) = remote.by_session.get_mut(session_id) else {
            return false;
        };
        if entry.preview.offer_id != offer_id || entry.request.is_some() {
            return false;
        }
        entry.request = Some(request);
        true
    }

    fn requested_offer(
        &self,
        session_id: &str,
        offer_id: &str,
        paste_after: bool,
    ) -> Option<ClipboardOfferKind> {
        self.remote()
            .by_session
            .get(session_id)
            .filter(|entry| {
                entry.preview.offer_id == offer_id
                    && entry
                        .request
                        .as_ref()
                        .is_some_and(|request| request.paste_after == paste_after)
            })
            .map(|entry| entry.preview.kind.clone())
    }
}

impl SessionRegistry {
    fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
            connecting: Mutex::new(HashSet::new()),
            paused: AtomicBool::new(false),
        }
    }

    fn begin_connect(self: &Arc<Self>, device_id: &str) -> Option<ConnectionAttempt> {
        let mut connecting = self.connecting.lock().unwrap_or_else(|p| p.into_inner());
        if self.is_paused()
            || self.has_device(device_id)
            || !connecting.insert(device_id.to_owned())
        {
            return None;
        }
        Some(ConnectionAttempt {
            registry: Arc::clone(self),
            device_id: device_id.to_owned(),
        })
    }

    fn register(
        &self,
        session: SessionInfo,
        commands: mpsc::Sender<SessionCommand>,
    ) -> tokio::sync::oneshot::Receiver<()> {
        let (lifetime, closed) = tokio::sync::oneshot::channel();
        let mut sessions = self
            .sessions
            .lock()
            .expect("session registry mutex poisoned");
        if self.is_paused() {
            return closed;
        }
        // Both ends see the same session IDs. Always keep the smaller ID so
        // simultaneous outgoing connections converge on the same socket.
        if sessions.values().any(|entry| {
            entry.info.device_id == session.device_id && entry.info.session_id <= session.session_id
        }) {
            return closed;
        }
        sessions.retain(|_, entry| entry.info.device_id != session.device_id);
        sessions.insert(
            session.session_id.clone(),
            SessionEntry {
                _lifetime: lifetime,
                info: session,
                commands,
            },
        );
        closed
    }

    fn is_paused(&self) -> bool {
        self.paused.load(Ordering::Acquire)
    }

    fn set_paused(&self, paused: bool) {
        let _ = self.persist_pause(paused, || Ok(()));
    }

    fn persist_pause(
        &self,
        paused: bool,
        persist: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<()> {
        let mut sessions = self.sessions.lock().unwrap_or_else(|p| p.into_inner());
        // Serialize disk publication and live state across concurrent UIs.
        persist()?;
        self.paused.store(paused, Ordering::Release);
        if paused {
            sessions.clear();
        }
        Ok(())
    }

    fn has_device(&self, device_id: &str) -> bool {
        self.sessions
            .lock()
            .expect("session registry mutex poisoned")
            .values()
            .any(|entry| entry.info.device_id == device_id)
    }

    fn revoke(&self, device_id: &str) {
        self.sessions
            .lock()
            .expect("session registry mutex poisoned")
            .retain(|_, entry| entry.info.device_id != device_id);
    }

    fn remove(&self, session_id: &str) {
        self.sessions
            .lock()
            .expect("session registry mutex poisoned")
            .remove(session_id);
    }

    fn all(&self) -> Vec<SessionInfo> {
        let mut sessions = self
            .sessions
            .lock()
            .expect("session registry mutex poisoned")
            .values()
            .map(|entry| entry.info.clone())
            .collect::<Vec<_>>();
        sessions.sort_by(|left, right| left.device_name.cmp(&right.device_name));
        sessions
    }

    async fn send(&self, session_id: &str, command: SessionCommand) -> Result<(), String> {
        let sender = self
            .sessions
            .lock()
            .expect("session registry mutex poisoned")
            .get(session_id)
            .map(|entry| entry.commands.clone())
            .ok_or_else(|| "session does not exist".to_owned())?;
        sender
            .send(command)
            .await
            .map_err(|_| "session command queue is closed".to_owned())
    }

    async fn broadcast_clipboard_offer(&self, offer_id: String, kind: ClipboardOfferKind) {
        let senders = self
            .sessions
            .lock()
            .expect("session registry mutex poisoned")
            .values()
            .map(|entry| entry.commands.clone())
            .collect::<Vec<_>>();
        for sender in senders {
            if sender
                .try_send(SessionCommand::ClipboardOffer {
                    offer_id: offer_id.clone(),
                    kind: kind.clone(),
                })
                .is_err()
            {
                warn!("skipped clipboard offer broadcast to busy or closed session");
            }
        }
    }
}

impl ApprovalBroker {
    fn new() -> Self {
        Self {
            pending: Mutex::new(HashMap::new()),
            changed: Condvar::new(),
        }
    }

    fn pending(&self) -> Vec<PendingPairing> {
        self.pending
            .lock()
            .expect("pairing broker mutex poisoned")
            .values()
            .map(|item| PendingPairing {
                session_id: item.candidate.session_id.clone(),
                device_id: item.candidate.device_id.clone(),
                device_name: item.candidate.device_name.clone(),
                public_key: item.candidate.public_key,
                comparison_code: item.candidate.comparison_code.clone(),
            })
            .collect()
    }

    fn decide(&self, session_id: &str, accepted: bool) -> bool {
        let mut pending = self.pending.lock().expect("pairing broker mutex poisoned");
        let Some(item) = pending.get_mut(session_id) else {
            return false;
        };
        item.decision = Some(accepted);
        self.changed.notify_all();
        true
    }
}

impl PairingApproval for ApprovalBroker {
    fn approve(&self, candidate: &PairingCandidate) -> bool {
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut pending = self.pending.lock().expect("pairing broker mutex poisoned");
        pending.insert(
            candidate.session_id.clone(),
            PendingDecision {
                candidate: candidate.clone(),
                decision: None,
            },
        );
        self.changed.notify_all();

        loop {
            let Some(item) = pending.get(candidate.session_id.as_str()) else {
                return false;
            };
            if let Some(decision) = item.decision {
                pending.remove(candidate.session_id.as_str());
                return decision;
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                pending.remove(candidate.session_id.as_str());
                return false;
            };
            let (next, _) = self
                .changed
                .wait_timeout(pending, remaining)
                .expect("pairing broker condvar poisoned");
            pending = next;
        }
    }
}

#[derive(Default)]
struct ClipboardSyncState {
    // A remote write and a local copy both replace the same system clipboard.
    // Keep its fingerprint for every poll, not just the first one after paste.
    last_seen: Mutex<(Option<isize>, Option<u64>)>,
}

impl ClipboardSyncState {
    fn new(core: &FreeSyncCore) -> Self {
        Self {
            last_seen: Mutex::new((core.clipboard_revision(), None)),
        }
    }

    fn has_unobserved_local_change(&self, core: &FreeSyncCore) -> bool {
        let current = core.clipboard_revision();
        let seen = self
            .last_seen
            .lock()
            .expect("clipboard state mutex poisoned")
            .0;
        current.is_some() && seen.is_some() && current != seen
    }

    fn poll(&self, core: &FreeSyncCore, offers: &FileOfferStore) -> Option<ClipboardContent> {
        let before = *self
            .last_seen
            .lock()
            .expect("clipboard state mutex poisoned");
        let revision = core.clipboard_revision();
        if revision.is_some() && before.0 == revision {
            return None;
        }
        let content = core.read_clipboard().ok()?;
        let fingerprint = content.as_ref().and_then(clipboard_fingerprint);
        let mut seen = self
            .last_seen
            .lock()
            .expect("clipboard state mutex poisoned");
        // A native clipboard read can span multiple OS calls. If a paste
        // landed meanwhile, discard this possibly stale snapshot.
        if *seen != before
            || (revision.is_some() && revision != core.clipboard_revision())
            || (revision.is_none() && seen.1 == fingerprint)
            || (content.is_some() && fingerprint.is_none())
        {
            if let Some(content) = content {
                cleanup_clipboard_content(content);
            }
            return None;
        }
        *seen = (revision, fingerprint);
        offers.remote().local_copy();
        if content.is_none() {
            offers.clear_local_offers();
        }
        content
    }

    fn finish_paste(
        &self,
        core: &FreeSyncCore,
        offers: &FileOfferStore,
        session_id: &str,
        offer_id: &str,
        content: ClipboardContent,
    ) -> Result<bool, String> {
        let mut seen = self
            .last_seen
            .lock()
            .expect("clipboard state mutex poisoned");
        let fingerprint = clipboard_fingerprint(&content);
        let request = offers
            .remove_remote_offer(offer_id, session_id)
            .ok_or_else(|| "paste request no longer active".to_owned())?;
        // A local copy supersedes an in-flight paste even when the clipboard
        // watcher has not yet seen the change. Never overwrite or replay it.
        if request.superseded || request.revision != core.clipboard_revision() {
            info!("discarded a pending paste after a local clipboard change");
            return Ok(false);
        }
        let image = matches!(
            content,
            ClipboardContent::ImageFile { .. } | ClipboardContent::Image { .. }
        );
        match content {
            ClipboardContent::ImageFile {
                mime_type, path, ..
            } => core.write_clipboard_image_file(&mime_type, &path),
            content => core.write_clipboard(content),
        }
        .map_err(|error| error.to_string())?;
        *seen = (core.clipboard_revision(), fingerprint);
        if image && seen.0.is_none() {
            // Native clipboards can re-encode PNG/TIFF. Use the representation
            // the watcher will actually observe, then release its temp file.
            if let Ok(Some(
                current @ (ClipboardContent::ImageFile { .. } | ClipboardContent::Image { .. }),
            )) = core.read_clipboard()
            {
                seen.1 = clipboard_fingerprint(&current).or(fingerprint);
                cleanup_clipboard_content(current);
            }
        }
        offers.clear_local_offers();
        if request.paste_after {
            if request.target.is_none()
                || request.target != core.platform().input.paste_target()
                || seen.0 != core.clipboard_revision()
            {
                info!(
                    "clipboard ready, skipping paste because the destination or clipboard changed"
                );
            } else if let Err(error) = core.replay_paste() {
                warn!(%error, "clipboard updated but paste replay failed");
            }
        }
        Ok(true)
    }
}

fn clipboard_fingerprint(content: &ClipboardContent) -> Option<u64> {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    match content {
        ClipboardContent::Text(text) => {
            0u8.hash(&mut hasher);
            text.hash(&mut hasher);
        }
        ClipboardContent::Image { mime_type, data } => {
            1u8.hash(&mut hasher);
            mime_type.hash(&mut hasher);
            hasher.write(data);
        }
        ClipboardContent::ImageFile {
            mime_type, path, ..
        } => return clipboard_fingerprint_image_file(mime_type, path).ok(),
        ClipboardContent::Files(files) => {
            2u8.hash(&mut hasher);
            for file in files {
                file.path.hash(&mut hasher);
                file.name.hash(&mut hasher);
                file.size.hash(&mut hasher);
            }
        }
    }
    Some(hasher.finish())
}

fn cleanup_clipboard_content(content: ClipboardContent) {
    if let ClipboardContent::ImageFile { path, .. } = content {
        let _ = std::fs::remove_file(path);
    }
}

fn clipboard_fingerprint_image_file(mime_type: &str, path: &Path) -> Result<u64, String> {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    1u8.hash(&mut hasher);
    mime_type.hash(&mut hasher);
    let mut file =
        File::open(path).map_err(|error| format!("open image transfer failed: {error}"))?;
    let mut buffer = vec![0u8; TRANSFER_CHUNK_SIZE];
    loop {
        let count = file
            .read(&mut buffer)
            .map_err(|error| format!("read image transfer failed: {error}"))?;
        if count == 0 {
            break;
        }
        hasher.write(&buffer[..count]);
    }
    Ok(hasher.finish())
}

fn clipboard_offer_kind(content: &ClipboardContent) -> ClipboardOfferKind {
    match content {
        ClipboardContent::Text(text) => ClipboardOfferKind::Text {
            preview: text.chars().take(180).collect(),
            length: text.chars().count() as u64,
        },
        ClipboardContent::Image { mime_type, data } => ClipboardOfferKind::Image {
            mime_type: mime_type.clone(),
            size: data.len() as u64,
        },
        ClipboardContent::ImageFile {
            mime_type, size, ..
        } => ClipboardOfferKind::Image {
            mime_type: mime_type.clone(),
            size: *size,
        },
        ClipboardContent::Files(files) => ClipboardOfferKind::Files {
            files: files
                .iter()
                .map(|file| ClipboardFilePreview {
                    name: file.name.clone(),
                    size: file.size,
                })
                .collect(),
        },
    }
}

#[derive(Clone)]
struct DaemonContext {
    core: Arc<FreeSyncCore>,
    registry: Arc<DiscoveryRegistry>,
    approval: Arc<ApprovalBroker>,
    identity: freesync_identity::DeviceIdentity,
    device_name: String,
    sessions: Arc<SessionRegistry>,
    clipboard_state: Arc<ClipboardSyncState>,
    file_offers: Arc<FileOfferStore>,
    layout: Arc<Mutex<ScreenLayout>>,
    runtime_info: RuntimeInfo,
}

#[derive(Clone)]
struct SessionServices {
    core: Arc<FreeSyncCore>,
    sessions: Arc<SessionRegistry>,
    clipboard_state: Arc<ClipboardSyncState>,
    file_offers: Arc<FileOfferStore>,
}

pub async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut lease = DaemonLease::acquire()?;
    let config = load_or_create()
        .map_err(|error| io::Error::other(format!("load FreeSync config failed: {error}")))?;
    let log_directory = log_dir().map_err(|error| {
        io::Error::other(format!("resolve FreeSync log directory failed: {error}"))
    })?;
    let log_path = init_file_logging(&log_directory, &config.log_filter).map_err(|error| {
        io::Error::other(format!("initialize FreeSync logging failed: {error}"))
    })?;
    let core = Arc::new(
        FreeSyncCore::new(PlatformServices::native(), config.device_name.clone()).map_err(
            |error| io::Error::other(format!("initialize native platform failed: {error}")),
        )?,
    );
    let identity_path = IdentityStore::default_path()
        .map_err(|error| io::Error::other(format!("resolve identity path failed: {error}")))?;
    let identity = IdentityStore::new(identity_path)
        .load_or_create()
        .map_err(|error| {
            io::Error::other(format!("load or create device identity failed: {error}"))
        })?;
    let trust_path = TrustStore::default_path()
        .map_err(|error| io::Error::other(format!("resolve trust store path failed: {error}")))?;
    let trust_store = TrustStore::new(trust_path);
    let approval = Arc::new(ApprovalBroker::new());
    let pairing = Arc::new(
        PairingServer::bind(
            SocketAddr::from(([0, 0, 0, 0], config.pairing_port)),
            identity.clone(),
            config.device_name.clone(),
            trust_store,
            Arc::clone(&approval) as Arc<dyn PairingApproval>,
            config.session_port,
        )
        .await?,
    );
    let pairing_address = pairing.local_addr()?;
    let session_listener = TcpListener::bind(("0.0.0.0", config.session_port)).await?;
    let session_port = session_listener.local_addr()?.port();
    let discovery = DiscoveryService::new()?;
    discovery.advertise(&DeviceAdvertisement {
        device_id: identity.device_id(),
        device_name: config.device_name.clone(),
        public_key: identity.public_key(),
        port: pairing_address.port(),
        session_port,
    })?;
    let registry = Arc::new(DiscoveryRegistry::new(identity.device_id()));
    reconnect::restore(&registry);
    let sessions = Arc::new(SessionRegistry::new());
    sessions.set_paused(config.sharing_paused);
    let clipboard_state = Arc::new(ClipboardSyncState::new(&core));
    let file_offers = Arc::new(FileOfferStore::new());
    let saved_layout = freesync_config::screen_layout_path()
        .and_then(|path| layout::load(&path))
        .unwrap_or_else(|error| {
            warn!(%error, "saved screen layout is unavailable; using an empty layout");
            ScreenLayout::default()
        });
    let layout = Arc::new(Mutex::new(saved_layout));
    let discovery_events = discovery.browse()?;
    let discovery_registry = Arc::clone(&registry);
    let discovery_runtime = tokio::runtime::Handle::current();
    let discovery_identity = identity.clone();
    let discovery_device_name = config.device_name.clone();
    let discovery_services = SessionServices {
        core: Arc::clone(&core),
        sessions: Arc::clone(&sessions),
        clipboard_state: Arc::clone(&clipboard_state),
        file_offers: Arc::clone(&file_offers),
    };
    let reconnect_task = tokio::spawn(reconnect::run(
        Arc::clone(&registry),
        identity.clone(),
        config.device_name.clone(),
        discovery_services.clone(),
    ));
    let discovery_task = tokio::task::spawn_blocking(move || {
        while let Ok(event) = discovery_events.recv() {
            match event {
                mdns_sd::ServiceEvent::ServiceResolved(service) => {
                    match parse_resolved_service(&service) {
                        Ok(Some(device)) => {
                            discovery_registry.update(device.clone());
                            // Auto-reconnect discovered trusted peers using a deterministic
                            // tie-breaker so both ends do not race simultaneously.
                            if discovery_identity.device_id() < device.device_id
                                && !discovery_services.sessions.has_device(&device.device_id)
                                && TrustStore::default_path()
                                    .ok()
                                    .map(TrustStore::new)
                                    .and_then(|store| {
                                        store.is_trusted(&device.device_id, &device.public_key).ok()
                                    })
                                    .unwrap_or(false)
                            {
                                let identity = discovery_identity.clone();
                                let device_name = discovery_device_name.clone();
                                let services = discovery_services.clone();
                                discovery_runtime.spawn(async move {
                                    if let Err(error) = start_outgoing_session(
                                        &device,
                                        &identity,
                                        &device_name,
                                        services.core,
                                        services.sessions,
                                        services.clipboard_state,
                                        services.file_offers,
                                    )
                                    .await
                                    {
                                        warn!(peer = %device.device_id, %error, "auto-reconnect session failed");
                                    }
                                });
                            }
                        }
                        Ok(None) => {}
                        Err(error) => warn!(%error, "ignored invalid discovery service"),
                    }
                }
                mdns_sd::ServiceEvent::ServiceRemoved(_, fullname) => {
                    discovery_registry.remove(&fullname);
                    reconnect::restore(&discovery_registry);
                }
                _ => {}
            }
        }
    });
    let pairing_task = {
        let pairing = Arc::clone(&pairing);
        let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_PAIRING_HANDLERS));
        tokio::spawn(async move {
            loop {
                match pairing.accept_stream().await {
                    Ok((stream, address)) => {
                        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
                            warn!(%address, "too many concurrent pairing requests");
                            continue;
                        };
                        let pairing = Arc::clone(&pairing);
                        tokio::spawn(async move {
                            let _permit = permit;
                            if let Err(error) = pairing.handle_stream(stream).await {
                                warn!(%address, %error, "pairing request failed");
                            }
                        });
                    }
                    Err(error) => {
                        warn!(%error, "pairing accept failed");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        })
    };
    let tls_server_config = build_server_config(&identity)
        .map_err(|error| io::Error::other(format!("build TLS server config failed: {error}")))?;
    let session_task = {
        let identity = identity.clone();
        let device_name = config.device_name.clone();
        let core = Arc::clone(&core);
        let session_registry = Arc::clone(&sessions);
        let clipboard_state = Arc::clone(&clipboard_state);
        let file_offers = Arc::clone(&file_offers);
        let handshake_permits = Arc::new(Semaphore::new(MAX_CONCURRENT_SESSION_HANDSHAKES));
        tokio::spawn(async move {
            loop {
                let (stream, address) = match session_listener.accept().await {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        warn!(%error, "session accept failed");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let Ok(permit) = Arc::clone(&handshake_permits).try_acquire_owned() else {
                    warn!(%address, "too many concurrent session handshakes");
                    continue;
                };
                let identity = identity.clone();
                let device_name = device_name.clone();
                let core = Arc::clone(&core);
                let sessions = Arc::clone(&session_registry);
                let clipboard_state = Arc::clone(&clipboard_state);
                let file_offers = Arc::clone(&file_offers);
                let tls_server_config = Arc::clone(&tls_server_config);
                tokio::spawn(async move {
                    let trust_store = match TrustStore::default_path() {
                        Ok(path) => TrustStore::new(path),
                        Err(error) => {
                            warn!(%address, %error, "session trust store unavailable");
                            return;
                        }
                    };
                    let session = accept_session_with_config(
                        stream,
                        &identity,
                        &device_name,
                        &trust_store,
                        tls_server_config,
                    )
                    .await;
                    drop(permit);
                    match session {
                        Ok(session) => {
                            run_authenticated_session(
                                session,
                                address,
                                core,
                                trust_store,
                                sessions,
                                clipboard_state,
                                file_offers,
                            )
                            .await
                        }
                        Err(error) => warn!(%address, %error, "session handshake rejected"),
                    }
                });
            }
        })
    };

    let clipboard_task = {
        let core = Arc::clone(&core);
        let sessions = Arc::clone(&sessions);
        let clipboard_state = Arc::clone(&clipboard_state);
        let file_offers = Arc::clone(&file_offers);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(Duration::from_millis(750));
            loop {
                ticker.tick().await;
                if sessions.is_paused() {
                    continue;
                }
                let Some(content) = clipboard_state.poll(&core, &file_offers) else {
                    continue;
                };
                match content {
                    ClipboardContent::Files(files) => {
                        let (offer_id, kind) = file_offers.register_local(files);
                        sessions.broadcast_clipboard_offer(offer_id, kind).await;
                    }
                    content => {
                        let (offer_id, kind) = file_offers.register_local_clipboard(content);
                        sessions.broadcast_clipboard_offer(offer_id, kind).await;
                    }
                }
            }
        })
    };

    let edge_switch_task = {
        let core = Arc::clone(&core);
        let sessions = Arc::clone(&sessions);
        let layout = Arc::clone(&layout);
        let local_device_id = identity.device_id();
        tokio::spawn(async move {
            run_edge_switcher(core, sessions, layout, local_device_id).await;
        })
    };

    let paste_task = start_paste_routing_task(
        Arc::clone(&core),
        Arc::clone(&sessions),
        Arc::clone(&file_offers),
    );

    let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
    let endpoint = Endpoint {
        address: listener.local_addr()?,
        token: uuid::Uuid::new_v4().to_string(),
        protocol_version: PROTOCOL_VERSION,
    };
    lease.publish(&endpoint)?;
    let runtime_info = RuntimeInfo {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        platform: std::env::consts::OS.to_owned(),
        pairing_port: pairing_address.port(),
        session_port,
        log_directory: log_directory.to_string_lossy().into_owned(),
        sharing_paused: sessions.is_paused(),
        input_capture: core.input_capture_status(),
        paste_capture: core.paste_capture_status(),
    };
    info!(
        address = %endpoint.address,
        device_name = %config.device_name,
        pairing_port = pairing_address.port(),
        session_port,
        log_path = %log_path.display(),
        "freesyncd started"
    );

    // Keep the signal receiver alive across accepts so a shutdown notification
    // cannot be discarded when an IPC connection wins the select.
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);
    loop {
        tokio::select! {
            result = listener.accept() => {
                let (stream, address) = match result {
                    Ok(accepted) => accepted,
                    Err(error) => {
                        warn!(%error, "IPC listener accept failed");
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        continue;
                    }
                };
                let token = Arc::new(endpoint.token.clone());
                tokio::spawn(handle_client(
                    stream,
                    address,
                    token,
                    DaemonContext {
                        core: Arc::clone(&core),
                        registry: Arc::clone(&registry),
                        approval: Arc::clone(&approval),
                        identity: identity.clone(),
                        device_name: config.device_name.clone(),
                        sessions: Arc::clone(&sessions),
                        clipboard_state: Arc::clone(&clipboard_state),
                        file_offers: Arc::clone(&file_offers),
                        layout: Arc::clone(&layout),
                        runtime_info: runtime_info.clone(),
                    },
                ));
            }
            result = &mut shutdown => {
                result?;
                break;
            }
        }
    }

    pairing_task.abort();
    session_task.abort();
    clipboard_task.abort();
    edge_switch_task.abort();
    if let Some(task) = paste_task {
        task.abort();
    }
    discovery_task.abort();
    reconnect_task.abort();
    let _ = discovery.shutdown();
    drop(lease);
    info!("freesyncd stopped");

    Ok(())
}

#[derive(Debug, Clone, Copy)]
enum EdgeDirection {
    Left,
    Right,
    Up,
    Down,
}

fn local_edge_anchor(screen_x: i32, screen_width: u32, direction: EdgeDirection) -> i32 {
    match direction {
        EdgeDirection::Right | EdgeDirection::Down => screen_x
            .saturating_add(screen_width as i32)
            .saturating_sub(8),
        EdgeDirection::Left | EdgeDirection::Up => screen_x.saturating_add(8),
    }
}

fn start_paste_routing_task(
    core: Arc<FreeSyncCore>,
    sessions: Arc<SessionRegistry>,
    file_offers: Arc<FileOfferStore>,
) -> Option<tokio::task::JoinHandle<()>> {
    Some(tokio::spawn(async move {
        loop {
            let (paste_events, paste_enabled) = match core.start_paste_listener() {
                Ok(pair) => {
                    core.set_paste_capture_status(true, "粘贴快捷键监听已就绪");
                    pair
                }
                Err(error) => {
                    core.set_paste_capture_status(
                        false,
                        format!("粘贴监听不可用，{error}。请检查辅助功能和输入监控权限"),
                    );
                    warn!(%error, "paste listener unavailable; will retry");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            let (event_sender, mut event_receiver) = mpsc::channel(8);
            let spawned = std::thread::Builder::new()
                .name("freesync-paste-event-bridge".to_owned())
                .spawn(move || {
                    while paste_events.recv().is_ok() {
                        if event_sender.blocking_send(()).is_err() {
                            break;
                        }
                    }
                });
            if spawned.is_err() {
                core.set_paste_capture_status(false, "无法启动粘贴监听线程，将自动重试");
                warn!("failed to spawn paste event bridge thread");
                tokio::time::sleep(Duration::from_secs(1)).await;
                continue;
            }
            {
                let mut remote = file_offers.remote();
                remote.listener = Some(paste_enabled);
                remote.refresh_listener();
            }
            while event_receiver.recv().await.is_some() {
                let offer = file_offers.remote().shortcut_offer().cloned();
                let Some(offer) = offer else {
                    continue;
                };
                let session_id = offer.session_id.clone();
                let command = request_command_for_offer(offer, true);
                if let Err(error) = sessions.send(&session_id, command).await {
                    warn!(%error, "clipboard request could not be queued");
                }
            }
            core.set_paste_capture_status(false, "粘贴监听已断开，正在恢复");
            warn!("paste listener disconnected; scheduling restart");
        }
    }))
}

mod activity;
mod finalize;
mod handoff;
mod layout;
mod outbound;
mod reconnect;
use handoff::run_edge_switcher;

async fn run_authenticated_session(
    session: Session,
    address: SocketAddr,
    core: Arc<FreeSyncCore>,
    trust_store: TrustStore,
    sessions: Arc<SessionRegistry>,
    clipboard_state: Arc<ClipboardSyncState>,
    file_offers: Arc<FileOfferStore>,
) {
    let (peer, mut reader, writer) = session.into_split();
    let (outgoing, driver) = outbound::Outgoing::start(peer, writer, core.transfer_tracker());
    tokio::pin!(driver);
    let session_id = outgoing.peer.session_id.clone();
    let (command_tx, mut command_rx) = mpsc::channel(128);
    let mut closed = sessions.register(
        SessionInfo {
            session_id: session_id.clone(),
            device_id: outgoing.peer.device_id.clone(),
            device_name: outgoing.peer.device_name.clone(),
            state: "connected".to_owned(),
        },
        command_tx,
    );
    info!(%address, peer = %outgoing.peer.device_id, binary_file_chunks = outgoing.peer.binary_file_chunks, "authenticated session established");
    let mut incoming_files = HashMap::new();
    let mut batches = finalize::Batches::default();
    let mut injected = handoff::Injected::new(&core);
    let mut heartbeat = tokio::time::interval(Duration::from_secs(3));
    let mut last_received = Instant::now();
    let mut last_trust_check = Instant::now();
    let mut revoked = false;
    loop {
        tokio::select! {
            _ = &mut closed => {
                revoked = true;
                break;
            }
            Some(result) = batches.jobs.join_next(), if !batches.jobs.is_empty() => {
                match result {
                    Ok(batch) => batches.complete(batch, &core, &clipboard_state, &file_offers, &session_id),
                    Err(error) => {
                        warn!(%error, "file finalization worker failed");
                        break;
                    }
                }
            }
            result = &mut driver => {
                if let Err(error) = result {
                    warn!(%address,%error,"session writer stopped");
                }
                break;
            }
            _ = heartbeat.tick() => {
                if last_received.elapsed()>Duration::from_secs(15) {
                    warn!(%address,"session heartbeat expired");
                    break;
                }
                if let Err(error) = outgoing.heartbeat(1) {
                    warn!(%address,%error,"heartbeat send failed");
                    break;
                }
            }
            command = command_rx.recv() => {
                let Some(command) = command else { break };
                let command = match command {
                    SessionCommand::CancelTransfer { transfer_id, direction, accepted } => {
                        let result = activity::cancel_transfer(
                            &core, &outgoing, &mut incoming_files, &mut batches, &file_offers, &transfer_id, direction,
                        );
                        let _ = accepted.send(result);
                        continue;
                    }
                    command => command,
                };
                if let SessionCommand::RequestClipboardOffer { offer_id, paste_after }
                    | SessionCommand::RequestFileOffer { offer_id, paste_after } = &command
                {
                    if *paste_after && clipboard_state.has_unobserved_local_change(&core) {
                        file_offers.remote().local_copy();
                        let _ = core.replay_paste();
                        continue;
                    }
                    if !file_offers.begin_request(&session_id, offer_id, PasteRequest::capture(&core, *paste_after)) {
                        continue;
                    }
                }
                if let Err(error) = outgoing.command(command) {
                    warn!(%address, %error, "outgoing session command failed");
                    break;
                }
            }
            result = reader.receive() => {
                last_received=Instant::now();
                let frame = match result {
                    Ok(frame) => frame,
                    Err(error) => {
                        warn!(%address,%error,"session receive failed");
                        break;
                    }
                };
                if last_trust_check.elapsed() >= Duration::from_secs(2) {
                    last_trust_check = Instant::now();
                    match trust_store.is_trusted(&outgoing.peer.device_id, &outgoing.peer.public_key) {
                        Ok(true) => {}
                        Ok(false) => {
                            warn!(%address, peer = %outgoing.peer.device_id, "session trust was revoked");
                            revoked = true;
                            break;
                        }
                        Err(error) => {
                            warn!(%address, %error, "transient trust store check error; retaining session until next check");
                        }
                    }
                }
                if frame.channel == Channel::Heartbeat && frame.message_type == 1 {
                    if let Err(error) = outgoing.heartbeat(2) {
                        warn!(%address,%error,"heartbeat response failed");
                        break;
                    }
                    continue;
                }
                if frame.channel == Channel::Input {
                    match injected.receive(frame,&file_offers,&session_id) {
                        Ok(Some(offer)) => {
                            if clipboard_state.has_unobserved_local_change(&core) {
                                file_offers.remote().local_copy();
                                let _ = core.replay_paste();
                                continue;
                            }
                            if file_offers.begin_request(&session_id, &offer.offer_id, PasteRequest::capture(&core, true)) {
                                let request=match offer.kind {
                                    ClipboardOfferKind::Files {..}=>ClipboardMessage::FileRequest {offer_id:offer.offer_id,paste_after:true},
                                    _=>ClipboardMessage::ContentRequest {content_id:offer.offer_id,paste_after:true},
                                };
                                if let Err(error)=outgoing.clipboard(request) {
                                    warn!(%address,%error,"remote paste request failed");
                                    break;
                                }
                            }
                        }
                        Ok(None)=>{}
                        Err(error)=>{
                            warn!(%address,%error,"input frame rejected");
                            break;
                        }
                    }
                    continue;
                }
                if frame.channel != Channel::Heartbeat {
                    let result = handle_business_frame(
                        &core,
                        &outgoing,
                        &mut incoming_files,
                        frame,
                        &clipboard_state,
                        &file_offers,
                        &mut batches,
                    );
                    match result {
                        Ok(true) => {}
                        Ok(false) => break,
                        Err(error) => {
                            warn!(%address, %error, "business frame rejected");
                            break;
                        }
                    }
                }
            }
        }
    }
    drop(injected);
    drop(incoming_files);
    if !revoked && !batches.jobs.is_empty() {
        batches
            .drain(&core, &clipboard_state, &file_offers, &session_id)
            .await;
    }
    drop(batches);
    core.transfer_tracker().close_session(
        &session_id,
        if revoked {
            "设备信任已撤销或会话被替换"
        } else {
            "连接已关闭，传输未完成"
        },
    );
    file_offers.remove_remote_session(&session_id);
    sessions.remove(&session_id);
    info!(%address, "authenticated session closed");
}

async fn shutdown_signal() -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut sigterm = signal::unix::signal(signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = signal::ctrl_c() => result,
            _ = sigterm.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        signal::ctrl_c().await
    }
}

fn decode_business(
    frame: SessionFrame,
    binary_file_chunks: bool,
) -> Result<BusinessMessage, String> {
    match (frame.channel, frame.message_type) {
        (Channel::File, freesync_session::BINARY_FILE_CHUNK) if binary_file_chunks => {
            let (transfer_id, offset, data) = freesync_session::decode_file_chunk(frame.payload)
                .map_err(|error| error.to_string())?;
            Ok(BusinessMessage::File(FileMessage::Chunk {
                transfer_id,
                offset,
                data,
            }))
        }
        (_, 1) => serde_json::from_slice(&frame.payload)
            .map_err(|error| format!("invalid business payload: {error}")),
        (_, kind) => Err(format!("unsupported business message type {kind}")),
    }
}

fn handle_business_frame(
    core: &FreeSyncCore,
    outgoing: &outbound::Outgoing,
    incoming_files: &mut HashMap<String, IncomingFile>,
    frame: SessionFrame,
    clipboard_state: &ClipboardSyncState,
    file_offers: &FileOfferStore,
    batches: &mut finalize::Batches,
) -> Result<bool, String> {
    let channel = frame.channel;
    let message = decode_business(frame, outgoing.peer.binary_file_chunks)?;
    match (channel, message) {
        (Channel::Control, BusinessMessage::Control(ControlMessage::Ping)) => {
            outgoing.send(BusinessMessage::Control(ControlMessage::Pong))?;
        }
        (Channel::Control, BusinessMessage::Control(ControlMessage::Pong)) => {}
        (Channel::Control, BusinessMessage::Control(ControlMessage::Close { .. })) => {
            return Ok(false);
        }
        (Channel::Clipboard, BusinessMessage::Clipboard(message)) => {
            let (content, content_id, paste_after) = match message {
                ClipboardMessage::Text {
                    content_id,
                    text,
                    paste_after,
                } => {
                    validate_id(&content_id, "clipboard content")?;
                    (ClipboardContent::Text(text), content_id, paste_after)
                }
                ClipboardMessage::Image {
                    content_id,
                    mime_type,
                    data,
                    paste_after,
                } => {
                    validate_id(&content_id, "clipboard content")?;
                    if mime_type.len() > 128 || mime_type.trim().is_empty() {
                        return Err("clipboard image MIME type is invalid".to_owned());
                    }
                    (
                        ClipboardContent::Image { mime_type, data },
                        content_id,
                        paste_after,
                    )
                }
                ClipboardMessage::TextOffer {
                    content_id,
                    preview,
                    length,
                } => {
                    validate_id(&content_id, "clipboard content")?;
                    if preview.chars().count() > 180 {
                        return Err("clipboard text preview is too long".to_owned());
                    }
                    file_offers.register_remote_clipboard(ClipboardOfferInfo {
                        offer_id: content_id,
                        session_id: outgoing.peer.session_id.clone(),
                        device_name: outgoing.peer.device_name.clone(),
                        kind: ClipboardOfferKind::Text { preview, length },
                    });
                    return Ok(true);
                }
                ClipboardMessage::ImageOffer {
                    content_id,
                    mime_type,
                    size,
                } => {
                    validate_id(&content_id, "clipboard content")?;
                    if mime_type.len() > 128 || mime_type.trim().is_empty() {
                        return Err("clipboard image MIME type is invalid".to_owned());
                    }
                    file_offers.register_remote_clipboard(ClipboardOfferInfo {
                        offer_id: content_id,
                        session_id: outgoing.peer.session_id.clone(),
                        device_name: outgoing.peer.device_name.clone(),
                        kind: ClipboardOfferKind::Image { mime_type, size },
                    });
                    return Ok(true);
                }
                ClipboardMessage::ContentRequest {
                    content_id,
                    paste_after,
                } => {
                    validate_id(&content_id, "clipboard content")?;
                    let content = file_offers.local_clipboard(&content_id);
                    outgoing.reply(content_id, content, paste_after)?;
                    return Ok(true);
                }
                ClipboardMessage::FileOffer { offer_id, files } => {
                    validate_id(&offer_id, "file offer")?;
                    if files.is_empty() || files.len() > 128 {
                        return Err("file offer is empty or too large".to_owned());
                    }
                    file_offers.register_remote(
                        offer_id,
                        outgoing.peer.session_id.clone(),
                        outgoing.peer.device_name.clone(),
                        files,
                    );
                    return Ok(true);
                }
                ClipboardMessage::FileRequest {
                    offer_id,
                    paste_after,
                } => {
                    validate_id(&offer_id, "file offer")?;
                    let content = file_offers
                        .local_files(&offer_id)
                        .map(|files| Arc::new(LocalContent(ClipboardContent::Files(files))));
                    outgoing.reply(offer_id, content, paste_after)?;
                    return Ok(true);
                }
            };
            let session_id = &outgoing.peer.session_id;
            if file_offers.requested_offer(session_id, &content_id, paste_after)
                != Some(clipboard_offer_kind(&content))
            {
                return Err("clipboard response does not match a pending request".to_owned());
            }
            activity::content_received(core, &outgoing.peer, &content_id, &content)?;
            let result =
                clipboard_state.finish_paste(core, file_offers, session_id, &content_id, content);
            activity::content_result(core, &outgoing.peer, &content_id, &result);
            if let Err(error) = result {
                warn!(%error, "clipboard delivery failed, keeping session open");
            }
        }
        (Channel::File, BusinessMessage::File(message)) => {
            let session_id = &outgoing.peer.session_id;
            if batches.ignores_cancelled(&message) {
                return Ok(true);
            }
            match &message {
                FileMessage::ImageBegin {
                    content_id,
                    mime_type,
                    total_size,
                    paste_after,
                    ..
                } => {
                    let expected = ClipboardOfferKind::Image {
                        mime_type: mime_type.clone(),
                        size: *total_size,
                    };
                    if batches.pending.values().any(|id| id == content_id)
                        || file_offers.requested_offer(session_id, content_id, *paste_after)
                            != Some(expected)
                    {
                        return Err("image response does not match a pending request".to_owned());
                    }
                }
                FileMessage::Begin {
                    offer_id: Some(offer_id),
                    file_name,
                    total_size,
                    file_index,
                    file_count,
                    paste_after,
                    ..
                } => {
                    let Some(ClipboardOfferKind::Files { files }) =
                        file_offers.requested_offer(session_id, offer_id, *paste_after)
                    else {
                        return Err("file response does not match a pending request".to_owned());
                    };
                    if files.len() != *file_count as usize
                        || files
                            .get(*file_index as usize)
                            .is_none_or(|file| file.name != *file_name || file.size != *total_size)
                        || batches.staged.get(offer_id).is_some_and(|done| {
                            done.iter().any(|file| file.file_index == *file_index)
                        })
                        || incoming_files.values().any(|file| {
                            file.offer_id.as_ref() == Some(offer_id)
                                && file.file_index == *file_index
                        })
                        || batches.pending.values().any(|id| id == offer_id)
                    {
                        return Err("file response differs from preview".to_owned());
                    }
                }
                FileMessage::End { transfer_id } => {
                    if let Some(transfer) = incoming_files.get(transfer_id)
                        && let Some(id) = transfer.clipboard_offer_id()
                        && file_offers
                            .requested_offer(session_id, id, transfer.paste_after)
                            .is_none()
                    {
                        return Err("transfer no longer matches the pending request".to_owned());
                    }
                }
                FileMessage::Cancel {
                    transfer_id,
                    reason,
                } => {
                    outgoing.cancel(transfer_id);
                    activity::cancel_incoming(
                        core,
                        &outgoing.peer,
                        incoming_files,
                        batches,
                        transfer_id,
                        reason,
                    );
                    // Before a stream starts its offer ID identifies the cancellation.
                    let offer_id = incoming_files
                        .get(transfer_id)
                        .and_then(IncomingFile::clipboard_offer_id)
                        .or_else(|| batches.pending.get(transfer_id).map(String::as_str))
                        .or_else(|| {
                            batches.staged.iter().find_map(|(offer, files)| {
                                files
                                    .iter()
                                    .any(|file| file.transfer_id == *transfer_id)
                                    .then_some(offer.as_str())
                            })
                        })
                        .unwrap_or(transfer_id)
                        .to_owned();
                    batches.remember_cancelled_transfer(transfer_id);
                    batches.remember_cancelled_offer(&offer_id);
                    if file_offers
                        .remote()
                        .by_session
                        .get(session_id)
                        .is_some_and(|entry| {
                            entry.preview.offer_id == offer_id && entry.request.is_some()
                        })
                    {
                        file_offers.remove_remote_offer(&offer_id, session_id);
                        batches.staged.remove(&offer_id);
                    }
                }
                _ => {}
            }
            if let Some(completed) =
                activity::file_message(core, &outgoing.peer, incoming_files, message)?
            {
                batches.stage(completed)?;
            }
        }
        (channel, _) => {
            return Err(format!("message does not match channel {channel:?}"));
        }
    }
    Ok(true)
}

fn map_input_message(message: InputMessage) -> Result<InputEvent, String> {
    Ok(match message {
        InputMessage::Key { key, pressed } => {
            if key.trim().is_empty() || key.len() > 128 {
                return Err("input key is invalid".to_owned());
            }
            InputEvent::Key(KeyEvent { key, pressed })
        }
        InputMessage::MouseMove { x, y, .. } => InputEvent::MouseMove(MouseMoveEvent { x, y }),
        InputMessage::Scroll {
            delta_x,
            delta_y,
            unit,
        } => {
            if delta_x.unsigned_abs() > 1_000_000 || delta_y.unsigned_abs() > 1_000_000 {
                return Err("scroll delta is out of range".into());
            }
            InputEvent::Scroll(freesync_platform::ScrollEvent {
                delta_x,
                delta_y,
                unit: match unit {
                    freesync_protocol::ScrollUnit::Wheel => freesync_platform::ScrollUnit::Wheel,
                    freesync_protocol::ScrollUnit::Pixels => freesync_platform::ScrollUnit::Pixels,
                },
            })
        }
        InputMessage::MouseButton { button, pressed } => {
            InputEvent::MouseButton(MouseButtonEvent {
                button: match button {
                    MouseButtonMessage::Left => MouseButton::Left,
                    MouseButtonMessage::Right => MouseButton::Right,
                    MouseButtonMessage::Middle => MouseButton::Middle,
                    MouseButtonMessage::Other(value) => MouseButton::Other(value),
                },
                pressed,
            })
        }
    })
}

fn handle_file_message(
    core: &FreeSyncCore,
    incoming_files: &mut HashMap<String, IncomingFile>,
    message: FileMessage,
) -> Result<Option<IncomingFile>, String> {
    match message {
        FileMessage::Begin {
            transfer_id,
            file_name,
            total_size,
            offer_id,
            file_index,
            file_count,
            paste_after,
        } => {
            validate_id(&transfer_id, "file transfer")?;
            if incoming_files.len() >= MAX_INCOMING_FILES {
                return Err("too many concurrent file transfers".to_owned());
            }
            let directory = core
                .default_transfer_directory()
                .map_err(|error| error.to_string())?;
            let path = safe_transfer_path(&directory, &file_name)?;
            let temporary_path = directory.join(format!(".freesync-{transfer_id}.part"));
            if incoming_files.contains_key(&transfer_id) {
                return Err("file transfer already exists".to_owned());
            }
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary_path)
                .map_err(|error| format!("create temporary file failed: {error}"))?;
            incoming_files.insert(
                transfer_id.clone(),
                IncomingFile {
                    transfer_id,
                    retained: false,
                    path,
                    temporary_path,
                    total_size,
                    received_size: 0,
                    file: Some(file),
                    offer_id,
                    file_index,
                    file_count: file_count.max(1),
                    paste_after,
                    image: None,
                },
            );
        }
        FileMessage::ImageBegin {
            transfer_id,
            content_id,
            mime_type,
            total_size,
            paste_after,
        } => {
            validate_id(&transfer_id, "image transfer")?;
            validate_id(&content_id, "clipboard content")?;
            if incoming_files.len() >= MAX_INCOMING_FILES {
                return Err("too many concurrent file transfers".to_owned());
            }
            validate_image_mime_type(&mime_type)?;
            let directory = core
                .default_transfer_directory()
                .map_err(|error| error.to_string())?;
            let temporary_path = directory.join(format!(".freesync-{transfer_id}.image.part"));
            if incoming_files.contains_key(&transfer_id) {
                return Err("file transfer already exists".to_owned());
            }
            let file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary_path)
                .map_err(|error| format!("create temporary image file failed: {error}"))?;
            incoming_files.insert(
                transfer_id.clone(),
                IncomingFile {
                    transfer_id,
                    retained: false,
                    path: temporary_path.clone(),
                    temporary_path,
                    total_size,
                    received_size: 0,
                    file: Some(file),
                    offer_id: None,
                    file_index: 0,
                    file_count: 1,
                    paste_after,
                    image: Some(IncomingImage {
                        content_id,
                        mime_type,
                    }),
                },
            );
        }
        FileMessage::Chunk {
            transfer_id,
            offset,
            data,
        } => {
            if data.len() > TRANSFER_CHUNK_SIZE {
                return Err("file chunk exceeds the 1 MiB transfer limit".to_owned());
            }
            let transfer = incoming_files
                .get_mut(&transfer_id)
                .ok_or_else(|| "file transfer does not exist".to_owned())?;
            if offset != transfer.received_size {
                return Err("file chunk offset is not contiguous".to_owned());
            }
            let next_size = transfer
                .received_size
                .checked_add(data.len() as u64)
                .ok_or_else(|| "file transfer size overflow".to_owned())?;
            if next_size > transfer.total_size {
                return Err("file chunk exceeds declared size".to_owned());
            }
            transfer
                .file
                .as_mut()
                .expect("unfinished transfer")
                .write_all(&data)
                .map_err(|error| format!("write file chunk failed: {error}"))?;
            transfer.received_size = next_size;
        }
        FileMessage::End { transfer_id } => {
            let transfer = incoming_files
                .remove(&transfer_id)
                .ok_or_else(|| "file transfer does not exist".to_owned())?;
            if transfer.received_size != transfer.total_size {
                return Err("file transfer ended before the declared size".to_owned());
            }
            return Ok(Some(transfer));
        }
        FileMessage::Cancel { transfer_id, .. } => {
            incoming_files.remove(&transfer_id);
        }
    }
    Ok(None)
}

fn validate_id(value: &str, label: &str) -> Result<(), String> {
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(format!("{label} id is invalid"));
    }
    Ok(())
}

fn validate_image_mime_type(mime_type: &str) -> Result<(), String> {
    if mime_type.len() > 128 || mime_type.trim().is_empty() || !mime_type.starts_with("image/") {
        return Err("clipboard image MIME type is invalid".to_owned());
    }
    Ok(())
}

fn safe_transfer_path(directory: &Path, file_name: &str) -> Result<PathBuf, String> {
    if file_name.trim().is_empty() || file_name.len() > 255 || file_name.contains(['/', '\\']) {
        return Err("file name is invalid".to_owned());
    }
    let path = Path::new(file_name);
    if path.is_absolute()
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err("file name must be a single relative name".to_owned());
    }
    Ok(directory.join(path))
}

fn unique_transfer_path(directory: &Path, file_name: &str) -> Result<PathBuf, String> {
    let base = safe_transfer_path(directory, file_name)?;
    if std::fs::symlink_metadata(&base).is_err() {
        return Ok(base);
    }
    let stem = Path::new(file_name)
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("file");
    let extension = Path::new(file_name)
        .extension()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty());
    for index in 1..=10_000u32 {
        let suffix = match extension {
            Some(extension) => format!(" ({index}).{extension}"),
            None => format!(" ({index})"),
        };
        let max_stem_bytes = 255usize.saturating_sub(suffix.len());
        let mut truncated_stem = stem.to_owned();
        while truncated_stem.len() > max_stem_bytes {
            truncated_stem.pop();
        }
        let candidate_name = format!("{truncated_stem}{suffix}");
        let candidate = directory.join(candidate_name);
        if std::fs::symlink_metadata(&candidate).is_err() {
            return Ok(candidate);
        }
    }
    Err("could not allocate a unique destination file name".to_owned())
}

fn protocol_clipboard(content: ClipboardContent) -> ClipboardData {
    match content {
        ClipboardContent::Text(text) => ClipboardData::Text(text),
        ClipboardContent::Image { mime_type, data } => ClipboardData::Image { mime_type, data },
        ClipboardContent::ImageFile {
            mime_type, size, ..
        } => ClipboardData::ImageReference { mime_type, size },
        ClipboardContent::Files(files) => ClipboardData::Files {
            files: files
                .into_iter()
                .map(|file| ClipboardFilePreview {
                    name: file.name,
                    size: file.size,
                })
                .collect(),
        },
    }
}

fn platform_clipboard(content: ClipboardData) -> Result<ClipboardContent, String> {
    match content {
        ClipboardData::Text(text) => Ok(ClipboardContent::Text(text)),
        ClipboardData::Image { mime_type, data } => Ok(ClipboardContent::Image { mime_type, data }),
        ClipboardData::ImageReference { .. } => {
            Err("image clipboard references cannot be written through IPC".to_owned())
        }
        ClipboardData::Files { .. } => {
            Err("file clipboard entries are created by a completed lazy transfer".to_owned())
        }
    }
}

async fn handle_client(
    stream: TcpStream,
    address: SocketAddr,
    token: Arc<String>,
    context: DaemonContext,
) {
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    let mut bytes = Vec::new();
    let mut authenticated = false;

    loop {
        bytes.clear();
        let read_limit = if authenticated {
            Duration::from_secs(60)
        } else {
            Duration::from_secs(5)
        };
        match tokio::time::timeout(read_limit, async {
            (&mut reader)
                .take((MAX_IPC_LINE_BYTES + 1) as u64)
                .read_until(b'\n', &mut bytes)
                .await
        })
        .await
        {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(_)) => {}
        }
        if bytes.len() > MAX_IPC_LINE_BYTES || *bytes.last().unwrap_or(&0) != b'\n' {
            warn!(%address, "IPC client sent oversized or unterminated request");
            break;
        }
        let Ok(line) = std::str::from_utf8(&bytes) else {
            warn!(%address, "IPC client sent non-UTF-8 request");
            break;
        };

        let response = match serde_json::from_str::<Request>(line) {
            Ok(Request::Hello {
                token: received,
                client,
            }) if received == *token => {
                authenticated = true;
                info!(%address, %client, "IPC client authenticated");
                Response::HelloAck {
                    daemon: "freesyncd".to_owned(),
                }
            }
            Ok(Request::Hello { .. }) => Response::Error {
                message: "IPC authentication failed".to_owned(),
            },
            Ok(Request::GetStatus) if authenticated => {
                let status = context.core.status();
                Response::Status {
                    state: status.state,
                    device_name: status.device_name,
                    device_id: context.identity.device_id(),
                }
            }
            Ok(Request::GetRuntimeInfo) if authenticated => {
                let mut info = context.runtime_info.clone();
                info.sharing_paused = context.sessions.is_paused();
                info.input_capture = context.core.input_capture_status();
                info.paste_capture = context.core.paste_capture_status();
                Response::RuntimeInfo { info }
            }
            Ok(Request::SetSharingPaused { paused }) if authenticated => {
                match context.sessions.persist_pause(paused, || {
                    let mut config = load_or_create()?;
                    config.sharing_paused = paused;
                    freesync_config::save(&config)
                }) {
                    Ok(()) => Response::SharingUpdated,
                    Err(error) => Response::Error {
                        message: format!("无法保存共享状态，{error}"),
                    },
                }
            }
            Ok(Request::ListDevices) if authenticated => match TrustStore::default_path() {
                Ok(path) => match context.registry.all(&TrustStore::new(path)) {
                    Ok(devices) => Response::Devices { devices },
                    Err(error) => Response::Error {
                        message: error.to_string(),
                    },
                },
                Err(error) => Response::Error {
                    message: error.to_string(),
                },
            },
            Ok(Request::ListPendingPairings) if authenticated => Response::PendingPairings {
                pairings: context.approval.pending(),
            },
            Ok(Request::ListTransfers) if authenticated => Response::Transfers {
                transfers: context.core.transfer_tracker().all(),
            },
            Ok(Request::CancelTransfer {
                session_id,
                transfer_id,
                direction,
            }) if authenticated => {
                match activity::request_cancel(
                    &context.sessions,
                    &session_id,
                    transfer_id,
                    direction,
                )
                .await
                {
                    Ok(()) => Response::TransferCancelled,
                    Err(message) => Response::Error { message },
                }
            }
            Ok(Request::ListSessions) if authenticated => Response::Sessions {
                sessions: context.sessions.all(),
            },
            Ok(Request::GetClipboard) if authenticated => match context.core.read_clipboard() {
                Ok(content) => {
                    let response = Response::Clipboard {
                        content: content.clone().map(protocol_clipboard),
                    };
                    if let Some(content) = content {
                        cleanup_clipboard_content(content);
                    }
                    response
                }
                Err(error) => Response::Error {
                    message: error.to_string(),
                },
            },
            Ok(Request::SetClipboard { content }) if authenticated => {
                match platform_clipboard(content) {
                    Ok(content) => match context.core.write_clipboard(content) {
                        Ok(()) => Response::ClipboardUpdated,
                        Err(error) => Response::Error {
                            message: error.to_string(),
                        },
                    },
                    Err(message) => Response::Error { message },
                }
            }
            Ok(Request::ClearClipboard) if authenticated => match context.core.clear_clipboard() {
                Ok(()) => Response::ClipboardUpdated,
                Err(error) => Response::Error {
                    message: error.to_string(),
                },
            },
            Ok(Request::GetTransferDirectory) if authenticated => {
                match context.core.default_transfer_directory() {
                    Ok(path) => Response::TransferDirectory {
                        path: path.display().to_string(),
                    },
                    Err(error) => Response::Error {
                        message: error.to_string(),
                    },
                }
            }
            Ok(Request::ListClipboardOffers) if authenticated => Response::ClipboardOffers {
                offers: context.file_offers.remote_clipboard_offers(),
            },
            Ok(Request::PasteClipboardOffer {
                session_id,
                offer_id,
            }) if authenticated => {
                match context
                    .file_offers
                    .remote_clipboard_offers()
                    .into_iter()
                    .find(|offer| offer.offer_id == offer_id && offer.session_id == session_id)
                {
                    Some(offer) => {
                        let session_id = offer.session_id.clone();
                        match context
                            .sessions
                            .send(&session_id, request_command_for_offer(offer, false))
                            .await
                        {
                            Ok(()) => Response::ClipboardPasteStarted,
                            Err(message) => Response::Error { message },
                        }
                    }
                    None => Response::Error {
                        message: "clipboard offer does not exist or has expired".to_owned(),
                    },
                }
            }
            Ok(Request::ListFileOffers) if authenticated => Response::FileOffers {
                offers: context.file_offers.remote_offers(),
            },
            Ok(Request::PasteFileOffer {
                session_id,
                offer_id,
            }) if authenticated => {
                match context
                    .file_offers
                    .remote_offers()
                    .into_iter()
                    .find(|offer| offer.offer_id == offer_id && offer.session_id == session_id)
                {
                    Some(offer) => match context
                        .sessions
                        .send(
                            &offer.session_id,
                            SessionCommand::RequestFileOffer {
                                offer_id: offer.offer_id,
                                paste_after: false,
                            },
                        )
                        .await
                    {
                        Ok(()) => Response::FilePasteStarted,
                        Err(message) => Response::Error { message },
                    },
                    None => Response::Error {
                        message: "file offer does not exist or has expired".to_owned(),
                    },
                }
            }
            Ok(Request::SendFile { session_id, path }) if authenticated => {
                let path = PathBuf::from(path);
                match std::fs::metadata(&path) {
                    Ok(metadata) if metadata.is_file() => {
                        match outbound::request_file_send(
                            &context.sessions,
                            &session_id,
                            path,
                            metadata.len(),
                        )
                        .await
                        {
                            Ok(()) => Response::FileSendStarted,
                            Err(message) => Response::Error { message },
                        }
                    }
                    Ok(_) => Response::Error {
                        message: "file path is not a regular file".to_owned(),
                    },
                    Err(error) => Response::Error {
                        message: format!("file is not readable: {error}"),
                    },
                }
            }
            Ok(Request::GetLayout) if authenticated => Response::Layout {
                layout: context
                    .layout
                    .lock()
                    .expect("layout mutex poisoned")
                    .clone(),
            },
            Ok(Request::SetLayout { layout }) if authenticated => {
                match freesync_config::screen_layout_path()
                    .and_then(|path| layout::save_and_replace(&path, &context.layout, layout))
                {
                    Ok(layout) => Response::Layout { layout },
                    Err(error) => Response::Error {
                        message: format!("保存屏幕布局失败，当前设置未改变 · {error}"),
                    },
                }
            }
            Ok(Request::AddManualDevice {
                address,
                pairing_port,
                session_port,
            }) if authenticated => {
                let result =
                    add_manual_device(&context, &address, pairing_port, session_port).await;
                match result {
                    Ok(device) => Response::DeviceAdded { device },
                    Err(message) => Response::Error { message },
                }
            }
            Ok(Request::StartPairing { device_id }) if authenticated => {
                if context.registry.get(&device_id).is_none() {
                    Response::Error {
                        message: "discovered device is no longer available".to_owned(),
                    }
                } else {
                    let registry = Arc::clone(&context.registry);
                    let approval = Arc::clone(&context.approval);
                    let identity = context.identity.clone();
                    let device_name = context.device_name.clone();
                    let services = SessionServices {
                        core: Arc::clone(&context.core),
                        sessions: Arc::clone(&context.sessions),
                        clipboard_state: Arc::clone(&context.clipboard_state),
                        file_offers: Arc::clone(&context.file_offers),
                    };
                    tokio::spawn(async move {
                        let result = start_pairing(
                            &registry,
                            approval,
                            &identity,
                            &device_name,
                            &device_id,
                            services,
                        )
                        .await;
                        match result {
                            Response::PairingResult { paired: true, .. } => {
                                info!(%device_id, "pairing completed")
                            }
                            Response::PairingResult {
                                paired: false,
                                message,
                            } => warn!(%device_id, %message, "pairing rejected"),
                            Response::Error { message } => {
                                warn!(%device_id, %message, "pairing failed")
                            }
                            _ => {}
                        }
                    });
                    Response::PairingStarted
                }
            }
            Ok(Request::ConnectDevice { device_id }) if authenticated => {
                if context.sessions.is_paused() {
                    Response::Error {
                        message: "共享已暂停，请先恢复共享再连接设备".to_owned(),
                    }
                } else if let Some(device) = context.registry.get(&device_id) {
                    if context.sessions.has_device(&device_id) {
                        Response::ConnectionStarted
                    } else {
                        let is_trusted = TrustStore::default_path()
                            .ok()
                            .map(TrustStore::new)
                            .and_then(|store| {
                                store.is_trusted(&device.device_id, &device.public_key).ok()
                            })
                            .unwrap_or(false);
                        if !is_trusted {
                            Response::Error {
                                message: "device is not trusted; pair first".to_owned(),
                            }
                        } else {
                            let identity = context.identity.clone();
                            let device_name = context.device_name.clone();
                            let core = Arc::clone(&context.core);
                            let sessions = Arc::clone(&context.sessions);
                            let clipboard_state = Arc::clone(&context.clipboard_state);
                            let file_offers = Arc::clone(&context.file_offers);
                            tokio::spawn(async move {
                                if let Err(error) = start_outgoing_session(
                                    &device,
                                    &identity,
                                    &device_name,
                                    core,
                                    sessions,
                                    clipboard_state,
                                    file_offers,
                                )
                                .await
                                {
                                    warn!(peer = %device.device_id, %error, "manual reconnect session failed");
                                }
                            });
                            Response::ConnectionStarted
                        }
                    }
                } else {
                    Response::Error {
                        message: "discovered device is no longer available".to_owned(),
                    }
                }
            }
            Ok(Request::DecidePairing {
                session_id,
                accepted,
            }) if authenticated => {
                if context.approval.decide(&session_id, accepted) {
                    Response::PairingStarted
                } else {
                    Response::Error {
                        message: "pairing request was not found or expired".to_owned(),
                    }
                }
            }
            Ok(Request::RevokeDevice { device_id }) if authenticated => {
                match TrustStore::default_path() {
                    Ok(path) => match TrustStore::new(path).remove(&device_id) {
                        Ok(()) => {
                            context.sessions.revoke(&device_id);
                            Response::DeviceRevoked
                        }
                        Err(error) => Response::Error {
                            message: error.to_string(),
                        },
                    },
                    Err(error) => Response::Error {
                        message: error.to_string(),
                    },
                }
            }
            Ok(_) if !authenticated => Response::Error {
                message: "IPC client is not authenticated".to_owned(),
            },
            Ok(_) => Response::Error {
                message: "IPC request is not supported".to_owned(),
            },
            Err(error) => Response::Error {
                message: format!("invalid IPC request: {error}"),
            },
        };

        let Ok(mut data) = serde_json::to_vec(&response) else {
            break;
        };
        data.push(b'\n');
        if writer.write_all(&data).await.is_err() || writer.flush().await.is_err() {
            break;
        }
    }
}

async fn add_manual_device(
    context: &DaemonContext,
    address: &str,
    pairing_port: u16,
    expected_session_port: u16,
) -> Result<IpcDevice, String> {
    let ip = IpAddr::from_str(address.trim()).map_err(|_| "请输入有效的 IP 地址".to_owned())?;
    if pairing_port == 0 {
        return Err("配对端口无效".to_owned());
    }
    let peer = probe(SocketAddr::new(ip, pairing_port))
        .await
        .map_err(|error| format!("无法连接目标设备：{error}"))?;
    if expected_session_port != 0 && peer.session_port != expected_session_port {
        return Err(format!(
            "目标设备会话端口为 {}，当前输入为 {}。请确认两台设备版本一致",
            peer.session_port, expected_session_port
        ));
    }
    if peer.device_id == context.identity.device_id() {
        return Err("不能添加本机设备".to_owned());
    }
    let advertisement = DeviceAdvertisement {
        device_id: peer.device_id.clone(),
        device_name: peer.device_name.clone(),
        public_key: peer.public_key,
        port: pairing_port,
        session_port: peer.session_port,
    };
    advertisement
        .validate()
        .map_err(|error| format!("目标设备身份无效：{error}"))?;
    let device = DiscoveredDevice {
        instance_name: format!("manual-{}-{}", address, peer.device_id),
        device_id: peer.device_id,
        device_name: peer.device_name,
        public_key: peer.public_key,
        addresses: vec![ip],
        port: pairing_port,
        session_port: peer.session_port,
    };
    reconnect::remember(&device).map_err(|error| format!("无法保存设备地址，{error}"))?;
    context.registry.update(device.clone());
    let trusted = TrustStore::default_path()
        .map(TrustStore::new)
        .map_err(|error| error.to_string())?
        .is_trusted(&device.device_id, &device.public_key)
        .map_err(|error| error.to_string())?;
    Ok(IpcDevice {
        instance_name: device.instance_name,
        device_id: device.device_id,
        device_name: device.device_name,
        public_key: device.public_key,
        addresses: device
            .addresses
            .into_iter()
            .map(|address| address.to_string())
            .collect(),
        port: device.port,
        session_port: device.session_port,
        trusted,
    })
}

async fn start_pairing(
    registry: &DiscoveryRegistry,
    approval: Arc<ApprovalBroker>,
    identity: &freesync_identity::DeviceIdentity,
    device_name: &str,
    device_id: &str,
    services: SessionServices,
) -> Response {
    let Some(device) = registry.get(device_id) else {
        return Response::Error {
            message: "discovered device is no longer available".to_owned(),
        };
    };
    let trust_store = match TrustStore::default_path() {
        Ok(path) => TrustStore::new(path),
        Err(error) => {
            return Response::Error {
                message: error.to_string(),
            };
        }
    };
    let mut last_error = None;
    for address in socket_addresses(&device) {
        match pair_once(
            address,
            identity,
            device_name,
            &device.device_id,
            device.public_key,
            &trust_store,
            Arc::clone(&approval) as Arc<dyn PairingApproval>,
        )
        .await
        {
            Ok(true) => {
                let session_registry = Arc::clone(&services.sessions);
                let session_core = Arc::clone(&services.core);
                let session_identity = identity.clone();
                let session_device_name = device_name.to_owned();
                let session_device = device.clone();
                let session_clipboard_state = Arc::clone(&services.clipboard_state);
                let session_file_offers = Arc::clone(&services.file_offers);
                tokio::spawn(async move {
                    if let Err(error) = start_outgoing_session(
                        &session_device,
                        &session_identity,
                        &session_device_name,
                        session_core,
                        session_registry,
                        session_clipboard_state,
                        session_file_offers,
                    )
                    .await
                    {
                        warn!(peer = %session_device.device_id, %error, "outgoing session failed");
                    }
                });
                return Response::PairingResult {
                    paired: true,
                    message: "paired".to_owned(),
                };
            }
            Ok(false) => {
                return Response::PairingResult {
                    paired: false,
                    message: "pairing was rejected".to_owned(),
                };
            }
            Err(error) => last_error = Some(error.to_string()),
        }
    }
    Response::Error {
        message: last_error.unwrap_or_else(|| "discovered device has no usable address".to_owned()),
    }
}

async fn start_outgoing_session(
    device: &DiscoveredDevice,
    identity: &freesync_identity::DeviceIdentity,
    device_name: &str,
    core: Arc<FreeSyncCore>,
    sessions: Arc<SessionRegistry>,
    clipboard_state: Arc<ClipboardSyncState>,
    file_offers: Arc<FileOfferStore>,
) -> Result<(), String> {
    let Some(_attempt) = sessions.begin_connect(&device.device_id) else {
        return Ok(());
    };
    let trust_store = TrustStore::default_path()
        .map(TrustStore::new)
        .map_err(|error| error.to_string())?;
    let expected_peer = freesync_identity::TrustedDevice {
        device_id: device.device_id.clone(),
        device_name: device.device_name.clone(),
        public_key: device.public_key,
    };
    let mut last_error = None;
    for address in session_socket_addresses(device) {
        match connect_session(address, identity, device_name, &expected_peer, &trust_store).await {
            Ok(session) => {
                run_authenticated_session(
                    session,
                    address,
                    core,
                    trust_store,
                    sessions,
                    clipboard_state,
                    file_offers,
                )
                .await;
                return Ok(());
            }
            Err(error) => last_error = Some(error.to_string()),
        }
    }
    Err(last_error.unwrap_or_else(|| "discovered device has no session address".to_owned()))
}

#[cfg(test)]
#[path = "clipboard_tests.rs"]
mod clipboard_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use freesync_platform::PlatformServices;

    #[test]
    fn file_clipboard_offer_routes_to_file_channel_request() {
        let command = request_command_for_offer(
            ClipboardOfferInfo {
                offer_id: "offer-files".to_owned(),
                session_id: "session-1".to_owned(),
                device_name: "Peer".to_owned(),
                kind: ClipboardOfferKind::Files {
                    files: vec![ClipboardFilePreview {
                        name: "large.iso".to_owned(),
                        size: 128 * 1024 * 1024,
                    }],
                },
            },
            true,
        );
        assert!(matches!(
            command,
            SessionCommand::RequestFileOffer {
                offer_id,
                paste_after: true,
            } if offer_id == "offer-files"
        ));
    }

    #[test]
    fn input_messages_map_to_platform_events() {
        assert_eq!(
            map_input_message(InputMessage::Key {
                key: "Enter".to_owned(),
                pressed: true,
            })
            .unwrap(),
            InputEvent::Key(KeyEvent {
                key: "Enter".to_owned(),
                pressed: true,
            })
        );
        assert_eq!(
            map_input_message(InputMessage::MouseButton {
                button: MouseButtonMessage::Right,
                pressed: false,
            })
            .unwrap(),
            InputEvent::MouseButton(MouseButtonEvent {
                button: MouseButton::Right,
                pressed: false,
            })
        );
    }

    #[test]
    fn unsafe_file_names_are_rejected() {
        let directory = Path::new("/tmp/freesync-transfers");
        for file_name in ["", ".", "..", "nested/file.txt", "..\\secret"] {
            assert!(
                safe_transfer_path(directory, file_name).is_err(),
                "{file_name}"
            );
        }
        assert_eq!(
            safe_transfer_path(directory, "notes.txt").unwrap(),
            directory.join("notes.txt")
        );
    }

    fn publish_received_file(core: &FreeSyncCore, transfer: IncomingFile) {
        finalize::Finalized::run(vec![transfer], Duration::ZERO, finalize::publish_no_replace)
            .publish(
                core,
                &ClipboardSyncState::default(),
                &FileOfferStore::new(),
                "session",
            );
    }

    #[test]
    fn file_messages_buffer_and_write_to_default_directory() {
        let core = FreeSyncCore::new(PlatformServices::mock(), "test".to_owned()).unwrap();
        let transfer_id = format!("test-{}", uuid::Uuid::new_v4());
        let file_name = format!("{transfer_id}.txt");
        let mut transfers = HashMap::new();
        handle_file_message(
            &core,
            &mut transfers,
            FileMessage::Begin {
                transfer_id: transfer_id.clone(),
                file_name: file_name.clone(),
                total_size: 5,
                offer_id: None,
                file_index: 0,
                file_count: 1,
                paste_after: false,
            },
        )
        .unwrap();
        handle_file_message(
            &core,
            &mut transfers,
            FileMessage::Chunk {
                transfer_id: transfer_id.clone(),
                offset: 0,
                data: b"hello".to_vec(),
            },
        )
        .unwrap();
        let file = handle_file_message(&core, &mut transfers, FileMessage::End { transfer_id })
            .unwrap()
            .unwrap();
        publish_received_file(&core, file);

        let path = core.default_transfer_directory().unwrap().join(file_name);
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn existing_destination_gets_a_unique_name() {
        let directory = std::env::temp_dir().join(format!("freesync-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let original = directory.join("notes.txt");
        std::fs::write(&original, b"old").unwrap();
        let next = unique_transfer_path(&directory, "notes.txt").unwrap();
        assert_eq!(next, directory.join("notes (1).txt"));
        let _ = std::fs::remove_dir_all(directory);
    }

    #[test]
    fn file_transfer_accepts_more_than_sixty_four_mebibytes() {
        let core = FreeSyncCore::new(PlatformServices::mock(), "test".to_owned()).unwrap();
        let transfer_id = format!("large-{}", uuid::Uuid::new_v4());
        let file_name = format!("{transfer_id}.bin");
        let total_size = 64 * 1024 * 1024 + 1;
        let mut transfers = HashMap::new();
        handle_file_message(
            &core,
            &mut transfers,
            FileMessage::Begin {
                transfer_id: transfer_id.clone(),
                file_name: file_name.clone(),
                total_size,
                offer_id: None,
                file_index: 0,
                file_count: 1,
                paste_after: false,
            },
        )
        .unwrap();
        let chunk = vec![0xA5; 1024 * 1024];
        let mut offset = 0u64;
        while offset < total_size {
            let remaining = (total_size - offset) as usize;
            let data = if remaining < chunk.len() {
                vec![0xA5; remaining]
            } else {
                chunk.clone()
            };
            handle_file_message(
                &core,
                &mut transfers,
                FileMessage::Chunk {
                    transfer_id: transfer_id.clone(),
                    offset,
                    data: data.clone(),
                },
            )
            .unwrap();
            offset += data.len() as u64;
        }
        let file = handle_file_message(&core, &mut transfers, FileMessage::End { transfer_id })
            .unwrap()
            .unwrap();
        publish_received_file(&core, file);

        let path = core.default_transfer_directory().unwrap().join(file_name);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), total_size);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn image_transfer_lands_in_a_temporary_file() {
        let core = FreeSyncCore::new(PlatformServices::mock(), "test".to_owned()).unwrap();
        let transfer_id = format!("image-{}", uuid::Uuid::new_v4());
        let total_size = 2 * 1024 * 1024 + 17;
        let mut transfers = HashMap::new();
        handle_file_message(
            &core,
            &mut transfers,
            FileMessage::ImageBegin {
                transfer_id: transfer_id.clone(),
                content_id: "image-offer".to_owned(),
                mime_type: "image/png".to_owned(),
                total_size,
                paste_after: false,
            },
        )
        .unwrap();

        let chunk = vec![0x5A; 1024 * 1024];
        let mut offset = 0u64;
        while offset < total_size {
            let remaining = (total_size - offset) as usize;
            let data = if remaining < chunk.len() {
                vec![0x5A; remaining]
            } else {
                chunk.clone()
            };
            handle_file_message(
                &core,
                &mut transfers,
                FileMessage::Chunk {
                    transfer_id: transfer_id.clone(),
                    offset,
                    data: data.clone(),
                },
            )
            .unwrap();
            offset += data.len() as u64;
        }

        let completed =
            handle_file_message(&core, &mut transfers, FileMessage::End { transfer_id })
                .unwrap()
                .expect("image transfer should complete");
        let image = completed.image.as_ref().unwrap();
        assert_eq!(image.content_id, "image-offer");
        assert_eq!(image.mime_type, "image/png");
        let path = completed.temporary_path.clone();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), total_size);
        drop(completed);
        assert!(!path.exists());
    }

    #[test]
    fn oversized_transfer_chunk_is_rejected() {
        let core = FreeSyncCore::new(PlatformServices::mock(), "test".to_owned()).unwrap();
        let transfer_id = format!("chunk-limit-{}", uuid::Uuid::new_v4());
        let mut transfers = HashMap::new();
        handle_file_message(
            &core,
            &mut transfers,
            FileMessage::ImageBegin {
                transfer_id: transfer_id.clone(),
                content_id: "image-offer".to_owned(),
                mime_type: "image/png".to_owned(),
                total_size: (TRANSFER_CHUNK_SIZE + 1) as u64,
                paste_after: false,
            },
        )
        .unwrap();
        let result = handle_file_message(
            &core,
            &mut transfers,
            FileMessage::Chunk {
                transfer_id,
                offset: 0,
                data: vec![0; TRANSFER_CHUNK_SIZE + 1],
            },
        );
        assert!(result.is_err());
        let error = result.err().expect("oversized chunk should have an error");
        assert!(error.contains("1 MiB"));
        drop(transfers);
    }

    #[test]
    fn cancelled_file_transfer_removes_partial_file() {
        let core = FreeSyncCore::new(PlatformServices::mock(), "test".to_owned()).unwrap();
        let transfer_id = format!("cancel-{}", uuid::Uuid::new_v4());
        let mut transfers = HashMap::new();
        handle_file_message(
            &core,
            &mut transfers,
            FileMessage::Begin {
                transfer_id: transfer_id.clone(),
                file_name: "cancelled.bin".to_owned(),
                total_size: 8,
                offer_id: None,
                file_index: 0,
                file_count: 1,
                paste_after: false,
            },
        )
        .unwrap();
        let temporary_path = core
            .default_transfer_directory()
            .unwrap()
            .join(format!(".freesync-{transfer_id}.part"));
        assert!(temporary_path.exists());

        handle_file_message(
            &core,
            &mut transfers,
            FileMessage::Cancel {
                transfer_id,
                reason: "user cancelled".to_owned(),
            },
        )
        .unwrap();

        assert!(transfers.is_empty());
        assert!(!temporary_path.exists());
    }

    #[test]
    fn incomplete_multi_file_offer_is_cleaned_up_on_session_close() {
        let core = FreeSyncCore::new(PlatformServices::mock(), "test".into()).unwrap();
        let transfer_id = uuid::Uuid::new_v4().to_string();
        let mut transfers = HashMap::new();
        handle_file_message(
            &core,
            &mut transfers,
            FileMessage::Begin {
                transfer_id: transfer_id.clone(),
                file_name: "first.txt".into(),
                total_size: 0,
                offer_id: Some("offer".into()),
                file_index: 0,
                file_count: 2,
                paste_after: false,
            },
        )
        .unwrap();
        let first = handle_file_message(&core, &mut transfers, FileMessage::End { transfer_id })
            .unwrap()
            .unwrap();
        let path = first.temporary_path.clone();
        let mut batches = finalize::Batches::default();
        batches.stage(first).unwrap();
        assert!(path.exists());
        drop(batches);
        assert!(!path.exists());
    }

    #[test]
    fn clipboard_state_suppresses_remote_echoes() {
        let core = FreeSyncCore::new(PlatformServices::mock(), String::new()).unwrap();
        let state = ClipboardSyncState::default();
        let offers = FileOfferStore::new();
        let local = ClipboardContent::Text("local".to_owned());
        core.write_clipboard(local.clone()).unwrap();
        assert_eq!(state.poll(&core, &offers), Some(local.clone()));
        offers.register_remote_clipboard(ClipboardOfferInfo {
            offer_id: "offer".into(),
            session_id: "peer".into(),
            device_name: "peer".into(),
            kind: ClipboardOfferKind::Text {
                preview: "peer".into(),
                length: 4,
            },
        });
        assert!(offers.begin_request("peer", "offer", PasteRequest::capture(&core, false)));
        state
            .finish_paste(
                &core,
                &offers,
                "peer",
                "offer",
                ClipboardContent::Text("peer".to_owned()),
            )
            .unwrap();
        assert_eq!(state.poll(&core, &offers), None);
        assert_eq!(state.poll(&core, &offers), None);
        core.write_clipboard(local.clone()).unwrap();
        assert_eq!(state.poll(&core, &offers), Some(local));
    }

    #[test]
    fn edge_handoff_keeps_the_cursor_on_the_active_local_edge() {
        assert_eq!(local_edge_anchor(0, 1920, EdgeDirection::Right), 1912);
        assert_eq!(local_edge_anchor(0, 1920, EdgeDirection::Left), 8);
        assert_eq!(local_edge_anchor(-1280, 2560, EdgeDirection::Right), 1272);
    }

    #[test]
    fn completed_file_offer_is_removed_only_for_its_session() {
        let offers = FileOfferStore::new();
        offers.register_remote(
            "offer-1".to_owned(),
            "session-1".to_owned(),
            "Mac".to_owned(),
            vec![ClipboardFilePreview {
                name: "large.bin".to_owned(),
                size: 128,
            }],
        );

        offers.remove_remote_offer("offer-1", "session-2");
        assert_eq!(offers.remote_offers().len(), 1);
        offers.remove_remote_offer("offer-1", "session-1");
        assert!(offers.remote_offers().is_empty());
    }

    #[test]
    fn remote_clipboard_replaces_previous_offer_for_the_same_session() {
        let offers = FileOfferStore::new();
        offers.register_remote_clipboard(ClipboardOfferInfo {
            offer_id: "old".to_owned(),
            session_id: "session-1".to_owned(),
            device_name: "Mac".to_owned(),
            kind: ClipboardOfferKind::Text {
                preview: "old".to_owned(),
                length: 3,
            },
        });
        offers.register_remote_clipboard(ClipboardOfferInfo {
            offer_id: "other".to_owned(),
            session_id: "session-2".to_owned(),
            device_name: "Windows".to_owned(),
            kind: ClipboardOfferKind::Text {
                preview: "other".to_owned(),
                length: 5,
            },
        });
        offers.register_remote_clipboard(ClipboardOfferInfo {
            offer_id: "new".to_owned(),
            session_id: "session-1".to_owned(),
            device_name: "Mac".to_owned(),
            kind: ClipboardOfferKind::Image {
                mime_type: "image/png".to_owned(),
                size: 10,
            },
        });

        let current = offers.remote_clipboard_offers();
        assert_eq!(current.len(), 2);
        assert!(current.iter().any(|offer| offer.offer_id == "new"));
        assert!(current.iter().any(|offer| offer.offer_id == "other"));
        assert!(!current.iter().any(|offer| offer.offer_id == "old"));
    }

    #[test]
    fn new_local_file_clipboard_replaces_stale_offers() {
        let offers = FileOfferStore::new();
        let (first, _) = offers.register_local(vec![ClipboardFile {
            path: PathBuf::from("/tmp/first.txt"),
            name: "first.txt".to_owned(),
            size: 1,
        }]);
        let (second, _) = offers.register_local(vec![ClipboardFile {
            path: PathBuf::from("/tmp/second.txt"),
            name: "second.txt".to_owned(),
            size: 2,
        }]);

        assert!(offers.local_files(&first).is_none());
        assert_eq!(offers.local_files(&second).unwrap()[0].name, "second.txt");
    }

    #[test]
    fn clipboard_offer_kind_keeps_preview_metadata_only() {
        let kind = clipboard_offer_kind(&ClipboardContent::Text("第一行\n第二行".to_owned()));
        assert_eq!(
            kind,
            ClipboardOfferKind::Text {
                preview: "第一行\n第二行".to_owned(),
                length: 7,
            }
        );

        let kind = clipboard_offer_kind(&ClipboardContent::Image {
            mime_type: "image/png".to_owned(),
            data: vec![0; 32],
        });
        assert_eq!(
            kind,
            ClipboardOfferKind::Image {
                mime_type: "image/png".to_owned(),
                size: 32,
            }
        );
    }

    #[test]
    fn image_file_reference_keeps_the_same_fingerprint_as_inline_content() {
        let directory =
            std::env::temp_dir().join(format!("freesync-image-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("clipboard.png");
        let data = vec![0x89; TRANSFER_CHUNK_SIZE + 3];
        std::fs::write(&path, &data).unwrap();
        let inline = clipboard_fingerprint(&ClipboardContent::Image {
            mime_type: "image/png".to_owned(),
            data: data.clone(),
        });
        let reference = clipboard_fingerprint(&ClipboardContent::ImageFile {
            mime_type: "image/png".to_owned(),
            path: path.clone(),
            size: data.len() as u64,
        });
        assert_eq!(reference, inline);
        cleanup_clipboard_content(ClipboardContent::ImageFile {
            mime_type: "image/png".to_owned(),
            path: path.clone(),
            size: data.len() as u64,
        });
        assert!(!path.exists());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn unsafe_transfer_ids_and_excess_concurrent_transfers_are_rejected() {
        let directory = std::env::temp_dir().join(format!("freesync-tid-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let mut services = PlatformServices::mock();
        services.filesystem = Arc::new(freesync_platform::MockFilesystemAdapter::new(
            directory.clone(),
        ));
        let core = FreeSyncCore::new(services, "Test".to_owned()).unwrap();
        let mut incoming = HashMap::new();
        for bad_id in ["../escape", "a\\..\\b", "foo:bar", "has space", ".hidden"] {
            let result = handle_file_message(
                &core,
                &mut incoming,
                FileMessage::Begin {
                    transfer_id: bad_id.to_owned(),
                    file_name: "ok.txt".to_owned(),
                    total_size: 4,
                    offer_id: None,
                    file_index: 0,
                    file_count: 1,
                    paste_after: false,
                },
            );
            assert!(result.is_err(), "expected {bad_id:?} to be rejected");
        }
        assert!(incoming.is_empty());

        for i in 0..MAX_INCOMING_FILES {
            handle_file_message(
                &core,
                &mut incoming,
                FileMessage::Begin {
                    transfer_id: format!("transfer-{i}"),
                    file_name: format!("file-{i}.txt"),
                    total_size: 1,
                    offer_id: None,
                    file_index: 0,
                    file_count: 1,
                    paste_after: false,
                },
            )
            .unwrap();
        }
        let overflow = handle_file_message(
            &core,
            &mut incoming,
            FileMessage::Begin {
                transfer_id: "transfer-overflow".to_owned(),
                file_name: "overflow.txt".to_owned(),
                total_size: 1,
                offer_id: None,
                file_index: 0,
                file_count: 1,
                paste_after: false,
            },
        );
        assert!(overflow.is_err());
        drop(incoming);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn simultaneous_sessions_converge_independent_of_registration_order() {
        for ids in [["s1", "s2"], ["s2", "s1"]] {
            let registry = SessionRegistry::new();
            let mut lifetimes = Vec::new();
            for id in ids {
                let (sender, _receiver) = mpsc::channel(4);
                lifetimes.push((
                    id,
                    registry.register(
                        SessionInfo {
                            session_id: id.into(),
                            device_id: "peer-1".into(),
                            device_name: "Peer".into(),
                            state: "connected".into(),
                        },
                        sender,
                    ),
                ));
            }
            assert_eq!(registry.all().len(), 1);
            assert_eq!(registry.all()[0].session_id, "s1");
            assert!(registry.has_device("peer-1"));
            for (id, mut closed) in lifetimes {
                assert_eq!(
                    closed.try_recv().unwrap_err(),
                    if id == "s1" {
                        tokio::sync::oneshot::error::TryRecvError::Empty
                    } else {
                        tokio::sync::oneshot::error::TryRecvError::Closed
                    }
                );
            }
        }
    }

    #[test]
    fn outgoing_connection_attempts_are_exclusive_and_release_on_drop() {
        let registry = Arc::new(SessionRegistry::new());
        let first = registry.begin_connect("peer").unwrap();
        assert!(registry.begin_connect("peer").is_none());
        assert!(registry.begin_connect("other").is_some());
        drop(first);
        assert!(registry.begin_connect("peer").is_some());
    }

    #[test]
    fn paused_sharing_closes_sessions_and_blocks_reconnect_until_resumed() {
        let registry = Arc::new(SessionRegistry::new());
        let info = SessionInfo {
            session_id: "pause-session".into(),
            device_id: "peer".into(),
            device_name: "Peer".into(),
            state: "connected".into(),
        };
        let (sender, _receiver) = mpsc::channel(4);
        let mut closed = registry.register(info.clone(), sender);
        assert!(
            registry
                .persist_pause(true, || Err(io::Error::other("disk unavailable")))
                .is_err()
        );
        assert!(!registry.is_paused());
        assert!(registry.has_device("peer"));
        registry.set_paused(true);
        assert!(registry.all().is_empty());
        assert_eq!(
            closed.try_recv().unwrap_err(),
            tokio::sync::oneshot::error::TryRecvError::Closed
        );
        assert!(registry.begin_connect("peer").is_none());
        let (sender, _receiver) = mpsc::channel(4);
        let mut rejected = registry.register(info.clone(), sender);
        assert_eq!(
            rejected.try_recv().unwrap_err(),
            tokio::sync::oneshot::error::TryRecvError::Closed
        );
        assert!(registry.all().is_empty());
        registry.set_paused(false);
        assert!(registry.begin_connect("peer").is_some());
        let (sender, _receiver) = mpsc::channel(4);
        let _closed = registry.register(info, sender);
        assert!(registry.has_device("peer"));
    }

    #[tokio::test]
    async fn manual_connection_while_paused_returns_an_actionable_error_over_ipc() {
        let core = Arc::new(FreeSyncCore::new(PlatformServices::mock(), "Test".into()).unwrap());
        let identity = freesync_identity::DeviceIdentity::from_secret_bytes([81; 32]);
        let sessions = Arc::new(SessionRegistry::new());
        sessions.set_paused(true);
        let context = DaemonContext {
            registry: Arc::new(DiscoveryRegistry::new(identity.device_id())),
            approval: Arc::new(ApprovalBroker::new()),
            identity,
            device_name: "Test".into(),
            sessions: sessions.clone(),
            clipboard_state: Arc::new(ClipboardSyncState::new(&core)),
            file_offers: Arc::new(FileOfferStore::new()),
            layout: Arc::default(),
            runtime_info: RuntimeInfo {
                version: "test".into(),
                platform: "test".into(),
                pairing_port: 24800,
                session_port: 24801,
                log_directory: String::new(),
                sharing_paused: true,
                input_capture: core.input_capture_status(),
                paste_capture: core.paste_capture_status(),
            },
            core,
        };
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, address) = listener.accept().await.unwrap();
        let handler = tokio::spawn(handle_client(
            server,
            address,
            Arc::new("fixture".into()),
            context,
        ));
        let (reader, mut writer) = client.into_split();
        let mut reader = BufReader::new(reader);
        for request in [
            Request::Hello {
                token: "fixture".into(),
                client: "test".into(),
            },
            Request::ConnectDevice {
                device_id: "peer".into(),
            },
        ] {
            let mut bytes = serde_json::to_vec(&request).unwrap();
            bytes.push(b'\n');
            writer.write_all(&bytes).await.unwrap();
            let mut line = String::new();
            tokio::time::timeout(Duration::from_secs(1), reader.read_line(&mut line))
                .await
                .unwrap()
                .unwrap();
            let response: Response = serde_json::from_str(&line).unwrap();
            match request {
                Request::Hello { .. } => assert!(matches!(response, Response::HelloAck { .. })),
                Request::ConnectDevice { .. } => assert!(
                    matches!(response, Response::Error { message } if message.contains("请先恢复共享"))
                ),
                _ => unreachable!(),
            }
        }
        assert!(sessions.all().is_empty());
        assert!(sessions.connecting.lock().unwrap().is_empty());
        drop(reader);
        drop(writer);
        handler.await.unwrap();
    }

    #[tokio::test]
    async fn batches_drain_retains_completed_files_on_session_close() {
        let directory =
            std::env::temp_dir().join(format!("freesync-drain-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let mut services = PlatformServices::mock();
        services.filesystem = Arc::new(freesync_platform::MockFilesystemAdapter::new(
            directory.clone(),
        ));
        let core = FreeSyncCore::new(services, "Test".to_owned()).unwrap();
        let mut incoming = HashMap::new();
        handle_file_message(
            &core,
            &mut incoming,
            FileMessage::Begin {
                transfer_id: "drain-1".into(),
                file_name: "finished.txt".into(),
                total_size: 4,
                offer_id: None,
                file_index: 0,
                file_count: 1,
                paste_after: false,
            },
        )
        .unwrap();
        handle_file_message(
            &core,
            &mut incoming,
            FileMessage::Chunk {
                transfer_id: "drain-1".into(),
                offset: 0,
                data: b"done".to_vec(),
            },
        )
        .unwrap();
        let completed = handle_file_message(
            &core,
            &mut incoming,
            FileMessage::End {
                transfer_id: "drain-1".into(),
            },
        )
        .unwrap()
        .unwrap();

        let mut batches = finalize::Batches::default();
        batches.stage(completed).unwrap();
        batches
            .drain(
                &core,
                &ClipboardSyncState::default(),
                &FileOfferStore::new(),
                "s1",
            )
            .await;
        drop(batches);
        assert_eq!(
            std::fs::read(
                core.default_transfer_directory()
                    .unwrap()
                    .join("finished.txt")
            )
            .unwrap(),
            b"done"
        );
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn unobserved_local_clipboard_revision_change_is_detected() {
        use std::sync::atomic::{AtomicIsize, Ordering};
        struct RevClipboard(AtomicIsize);
        impl freesync_platform::ClipboardAdapter for RevClipboard {
            fn read(&self) -> freesync_platform::PlatformResult<Option<ClipboardContent>> {
                Ok(None)
            }
            fn write(&self, _: ClipboardContent) -> freesync_platform::PlatformResult<()> {
                Ok(())
            }
            fn clear(&self) -> freesync_platform::PlatformResult<()> {
                Ok(())
            }
            fn revision(&self) -> Option<isize> {
                Some(self.0.load(Ordering::Relaxed))
            }
        }
        let rev_clip = Arc::new(RevClipboard(AtomicIsize::new(10)));
        let platform = PlatformServices {
            clipboard: rev_clip.clone(),
            ..PlatformServices::mock()
        };
        let core = FreeSyncCore::new(platform, "Test".into()).unwrap();
        let state = ClipboardSyncState::new(&core);
        assert!(!state.has_unobserved_local_change(&core));
        rev_clip.0.store(11, Ordering::Relaxed);
        assert!(state.has_unobserved_local_change(&core));
    }

    #[test]
    fn unique_transfer_path_handles_long_names_and_broken_symlinks() {
        let directory =
            std::env::temp_dir().join(format!("freesync-unique-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(
                directory.join("does-not-exist"),
                directory.join("dangling.txt"),
            )
            .unwrap();
            let chosen = unique_transfer_path(&directory, "dangling.txt").unwrap();
            assert_eq!(chosen, directory.join("dangling (1).txt"));
        }
        let long_name = format!("{}.txt", "a".repeat(251));
        std::fs::write(directory.join(&long_name), b"x").unwrap();
        let chosen = unique_transfer_path(&directory, &long_name).unwrap();
        assert!(chosen.file_name().unwrap().to_str().unwrap().len() <= 255);
        std::fs::remove_dir_all(directory).unwrap();
    }
}
