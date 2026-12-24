use super::*;
use freesync_identity::{DeviceIdentity, TrustedDevice};
use freesync_platform::{InputAdapter, MockFilesystemAdapter, PlatformResult};
use freesync_protocol::{TransferDirection, TransferState};
use freesync_session::accept as accept_session;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc as sync_channel;

#[derive(Default)]
struct PasteInput {
    sender: Mutex<Option<sync_channel::Sender<()>>>,
    enabled: Arc<AtomicBool>,
    replays: AtomicUsize,
}

impl InputAdapter for PasteInput {
    fn inject(&self, _: InputEvent) -> PlatformResult<()> {
        panic!("paste must use replay_paste");
    }

    fn replay_paste(&self) -> PlatformResult<()> {
        assert!(!self.enabled.load(Ordering::Relaxed));
        self.replays.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn start_paste_listener(
        &self,
    ) -> PlatformResult<(sync_channel::Receiver<()>, Arc<AtomicBool>)> {
        let (tx, rx) = sync_channel::channel();
        *self.sender.lock().unwrap() = Some(tx);
        Ok((rx, self.enabled.clone()))
    }
}

pub(super) async fn wait_for(condition: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !condition() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("clipboard session did not reach expected state");
}

fn trusted(identity: &DeviceIdentity) -> TrustedDevice {
    TrustedDevice {
        device_id: identity.device_id(),
        device_name: "Test peer".into(),
        public_key: identity.public_key(),
    }
}

pub(super) async fn tls_pair(
    directory: &Path,
) -> (Session, Session, TrustStore, TrustStore, SocketAddr) {
    let source = DeviceIdentity::generate().unwrap();
    let target = DeviceIdentity::generate().unwrap();
    let source_trust = TrustStore::new(directory.join("source.json"));
    let target_trust = TrustStore::new(directory.join("target.json"));
    let peer = trusted(&target);
    source_trust.add(peer.clone()).unwrap();
    target_trust.add(trusted(&source)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (client, server) = tokio::join!(
        connect_session(address, &source, "Source", &peer, &source_trust),
        async {
            let (socket, _) = listener.accept().await.unwrap();
            accept_session(socket, &target, "Target", &target_trust).await
        }
    );
    (
        client.unwrap(),
        server.unwrap(),
        source_trust,
        target_trust,
        address,
    )
}

// Exercise both daemon command loops and the TLS wire, with different offer
// stores. Looking the requested ID up on the destination cannot pass this test.
#[tokio::test]
async fn remote_paste_requests_content_from_the_source_over_tls() {
    let directory = std::env::temp_dir().join(format!("freesync-paste-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let (client, server, source_trust, target_trust, address) = tls_pair(&directory).await;
    let source_sessions = Arc::new(SessionRegistry::new());
    let target_sessions = Arc::new(SessionRegistry::new());
    let source_offers = Arc::new(FileOfferStore::new());
    let target_offers = Arc::new(FileOfferStore::new());
    let input = Arc::new(PasteInput::default());
    let target_state = Arc::new(ClipboardSyncState::default());
    let platform = PlatformServices {
        input: input.clone(),
        filesystem: Arc::new(MockFilesystemAdapter::new(directory.clone())),
        ..PlatformServices::mock()
    };
    let target_core = Arc::new(FreeSyncCore::new(platform, "Target".into()).unwrap());
    let source_core =
        Arc::new(FreeSyncCore::new(PlatformServices::mock(), "Source".into()).unwrap());
    let sender = tokio::spawn(run_authenticated_session(
        client,
        address,
        source_core.clone(),
        source_trust,
        source_sessions.clone(),
        Arc::default(),
        source_offers.clone(),
    ));
    let receiver = tokio::spawn(run_authenticated_session(
        server,
        address,
        target_core.clone(),
        target_trust,
        target_sessions.clone(),
        target_state.clone(),
        target_offers.clone(),
    ));
    let routing = start_paste_routing_task(
        target_core.clone(),
        target_sessions.clone(),
        target_offers.clone(),
    )
    .unwrap();
    wait_for(|| !source_sessions.all().is_empty() && !target_sessions.all().is_empty()).await;

    let paste = || {
        input
            .sender
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .send(())
            .unwrap()
    };
    let text = ClipboardContent::Text("只有粘贴后才交付完整内容".repeat(40));
    let (id, kind) = source_offers.register_local_clipboard(text.clone());
    source_sessions.broadcast_clipboard_offer(id, kind).await;
    wait_for(|| input.enabled.load(Ordering::Relaxed)).await;
    assert_eq!(target_core.read_clipboard().unwrap(), None);
    paste();
    wait_for(|| input.replays.load(Ordering::Relaxed) == 1).await;
    assert_eq!(target_core.read_clipboard().unwrap(), Some(text.clone()));
    assert!(target_offers.remote_clipboard_offers().is_empty());
    assert_eq!(target_state.poll(&target_core, &target_offers), None);
    assert_eq!(target_state.poll(&target_core, &target_offers), None);
    let history = target_core.transfer_tracker().all();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].state, TransferState::Ready);
    assert_eq!(history[0].direction, TransferDirection::Incoming);
    assert_eq!(history[0].completed_bytes, history[0].total_bytes);
    assert_eq!(
        source_core.transfer_tracker().all()[0].state,
        TransferState::Completed
    );

    // IPC requests populate the clipboard without synthesizing a keystroke.
    let image_path = directory.join("source.png");
    let bytes = vec![0x84; TRANSFER_CHUNK_SIZE + 3];
    std::fs::write(&image_path, &bytes).unwrap();
    let (id, kind) = source_offers.register_local_clipboard(ClipboardContent::ImageFile {
        mime_type: "image/png".into(),
        path: image_path,
        size: bytes.len() as u64,
    });
    source_sessions.broadcast_clipboard_offer(id, kind).await;
    wait_for(|| input.enabled.load(Ordering::Relaxed)).await;
    assert_eq!(target_core.read_clipboard().unwrap(), Some(text));
    let offer = target_offers.remote_clipboard_offers().pop().unwrap();
    target_sessions
        .send(
            &offer.session_id.clone(),
            request_command_for_offer(offer, false),
        )
        .await
        .unwrap();
    wait_for(|| target_offers.remote_clipboard_offers().is_empty()).await;
    let image = ClipboardContent::Image {
        mime_type: "image/png".into(),
        data: bytes,
    };
    assert_eq!(target_core.read_clipboard().unwrap(), Some(image.clone()));
    assert_eq!(input.replays.load(Ordering::Relaxed), 1);
    assert_eq!(target_state.poll(&target_core, &target_offers), None);
    let image_history = target_core.transfer_tracker().all();
    assert_eq!(image_history[0].state, TransferState::Ready);
    assert_eq!(
        image_history[0].completed_bytes,
        (TRANSFER_CHUNK_SIZE + 3) as u64
    );

    // Removing the second file cancels a partially delivered batch. The
    // previous clipboard must survive, and the session must remain usable.
    let files: Vec<_> = ["a.txt", "b.txt"]
        .into_iter()
        .map(|name| ClipboardFile {
            path: directory.join(name),
            name: name.into(),
            size: 4,
        })
        .collect();
    for file in &files {
        std::fs::write(&file.path, b"data").unwrap();
    }
    let (id, kind) = source_offers.register_local(files.clone());
    source_sessions.broadcast_clipboard_offer(id, kind).await;
    wait_for(|| input.enabled.load(Ordering::Relaxed)).await;
    std::fs::remove_file(&files[1].path).unwrap();
    paste();
    wait_for(|| target_offers.remote_clipboard_offers().is_empty()).await;
    assert_eq!(target_core.read_clipboard().unwrap(), Some(image));
    assert_eq!(input.replays.load(Ordering::Relaxed), 1);
    let transfers = target_core.default_transfer_directory().unwrap();
    assert_eq!(std::fs::read_dir(&transfers).unwrap().count(), 0);
    assert_eq!(target_sessions.all().len(), 1);
    assert!(
        target_core
            .transfer_tracker()
            .all()
            .iter()
            .any(|item| item.state == TransferState::Cancelled)
    );
    assert!(
        source_core
            .transfer_tracker()
            .all()
            .iter()
            .any(|item| item.state == TransferState::Failed)
    );

    std::fs::write(&files[1].path, b"more").unwrap();
    let (id, kind) = source_offers.register_local(files);
    source_sessions.broadcast_clipboard_offer(id, kind).await;
    wait_for(|| input.enabled.load(Ordering::Relaxed)).await;
    assert_eq!(std::fs::read_dir(&transfers).unwrap().count(), 0);
    paste();
    wait_for(|| input.replays.load(Ordering::Relaxed) == 2).await;
    let Some(ClipboardContent::Files(received)) = target_core.read_clipboard().unwrap() else {
        panic!("missing file clipboard");
    };
    assert_eq!(received.len(), 2);
    assert_eq!(std::fs::read(&received[0].path).unwrap(), b"data");
    assert_eq!(std::fs::read(&received[1].path).unwrap(), b"more");
    assert_eq!(target_state.poll(&target_core, &target_offers), None);
    assert!(target_offers.remote_offers().is_empty());
    let history = target_core.transfer_tracker().all();
    assert!(
        history
            .iter()
            .take(2)
            .all(|item| item.state == TransferState::Ready && item.completed_bytes == 4)
    );
    sender.abort();
    receiver.abort();
    routing.abort();
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn same_offer_id_in_two_sessions_cannot_redirect_a_shortcut_or_a_reply() {
    let core = FreeSyncCore::new(PlatformServices::mock(), "target".into()).unwrap();
    let offers = FileOfferStore::new();
    let offer = |session_id: &str| ClipboardOfferInfo {
        offer_id: "shared-id".into(),
        session_id: session_id.into(),
        device_name: "Peer".into(),
        kind: ClipboardOfferKind::Text {
            preview: session_id.into(),
            length: 1,
        },
    };
    offers.register_remote_clipboard(offer("a"));
    assert_eq!(offers.remote().shortcut_offer(), Some(&offer("a")));
    assert!(offers.begin_request("a", "shared-id", PasteRequest::capture(&core, false)));
    offers.register_remote_clipboard(offer("b"));
    assert_eq!(offers.remote().shortcut_offer(), None);
    assert!(!offers.begin_request("b", "shared-id", PasteRequest::capture(&core, true)));
    assert_eq!(offers.requested_offer("b", "shared-id", false), None);
    assert_eq!(offers.requested_offer("a", "shared-id", true), None);
    assert_eq!(
        offers.requested_offer("a", "shared-id", false),
        Some(offer("a").kind)
    );
    offers.remove_remote_offer("shared-id", "a");
    assert_eq!(offers.remote_clipboard_offers(), vec![offer("b")]);
    assert_eq!(offers.remote().shortcut_offer(), None);
}

#[test]
fn changed_or_unknown_focus_never_replays_a_pending_paste() {
    let input = Arc::new(PasteInput::default());
    let core = FreeSyncCore::new(
        PlatformServices {
            input: input.clone(),
            ..PlatformServices::mock()
        },
        "Target".into(),
    )
    .unwrap();
    let store = FileOfferStore::new();
    let preview = |id: &str| ClipboardOfferInfo {
        offer_id: id.into(),
        session_id: "target".into(),
        device_name: "peer".into(),
        kind: ClipboardOfferKind::Text {
            preview: id.into(),
            length: 1,
        },
    };
    let state = ClipboardSyncState::default();
    for started_at in [None, Some(42)] {
        store.register_remote_clipboard(preview("a"));
        assert!(store.begin_request(
            "target",
            "a",
            PasteRequest {
                target: started_at,
                ..PasteRequest::capture(&core, true)
            }
        ));
        store.register_remote_clipboard(preview("b"));
        store.register_remote_clipboard(preview("c"));
        assert_eq!(
            store.requested_offer("target", "a", true),
            Some(preview("a").kind)
        );
        assert!(
            state
                .finish_paste(
                    &core,
                    &store,
                    "target",
                    "a",
                    ClipboardContent::Text("a".into())
                )
                .unwrap()
        );
        assert_eq!(
            core.read_clipboard().unwrap(),
            Some(ClipboardContent::Text("a".into()))
        );
        assert_eq!(input.replays.load(Ordering::Relaxed), 0);
        assert_eq!(store.remote_clipboard_offers(), vec![preview("c")]);
    }
    assert!(store.begin_request("target", "c", PasteRequest::capture(&core, true)));
    assert!(
        state
            .finish_paste(
                &core,
                &store,
                "target",
                "c",
                ClipboardContent::Text("c".into())
            )
            .unwrap()
    );
    assert_eq!(input.replays.load(Ordering::Relaxed), 1);
}

#[test]
fn image_source_is_retained_until_the_last_upload_finishes() {
    let store = FileOfferStore::new();
    let path = std::env::temp_dir().join(format!("freesync-image-{}.png", uuid::Uuid::new_v4()));
    std::fs::write(&path, b"image").unwrap();
    let (id, _) = store.register_local_clipboard(ClipboardContent::ImageFile {
        path: path.clone(),
        mime_type: "image/png".into(),
        size: 5,
    });
    let active = store.local_clipboard(&id).unwrap();
    store.register_local_clipboard(ClipboardContent::Text("new".into()));
    assert!(store.local_clipboard(&id).is_none());
    assert!(path.exists());
    drop(active);
    assert!(!path.exists());
}

async fn send_message(peer: &mut Session, channel: Channel, message: BusinessMessage) {
    peer.send(channel, 1, &serde_json::to_vec(&message).unwrap())
        .await
        .unwrap();
}

#[tokio::test]
async fn large_paste_services_key_releases_heartbeats_and_cancellation_mid_stream() {
    let directory = std::env::temp_dir().join(format!("freesync-bulk-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let (sender, mut peer, trust, _, address) = tls_pair(&directory).await;
    let sessions = Arc::new(SessionRegistry::new());
    let offers = Arc::new(FileOfferStore::new());
    let sender_id = sender.peer().session_id.clone();
    let path = directory.join("large.bin");
    // Unix set_len creates a sparse file. Avoid reserving 4 GiB on NTFS.
    let size = if cfg!(unix) {
        (1_u64 << 32) + 123
    } else {
        32 * 1024 * 1024
    };
    File::create(&path).unwrap().set_len(size).unwrap();
    let (id, kind) = offers.register_local(vec![ClipboardFile {
        path,
        name: "large.bin".into(),
        size,
    }]);
    let source_core =
        Arc::new(FreeSyncCore::new(PlatformServices::mock(), "Source".into()).unwrap());
    let task = tokio::spawn(run_authenticated_session(
        sender,
        address,
        source_core.clone(),
        trust,
        sessions.clone(),
        Arc::default(),
        offers.clone(),
    ));
    wait_for(|| !sessions.all().is_empty()).await;
    sessions.broadcast_clipboard_offer(id.clone(), kind).await;
    let release = InputMessage::Key {
        key: "Control".into(),
        pressed: false,
    };
    let mut active = None;
    let (mut key, mut heartbeat, mut cancelled) = (false, false, false);
    let mut offset = 0;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let frame = peer.receive().await.unwrap();
            if frame.channel == Channel::Heartbeat {
                if frame.message_type == 2 {
                    assert!(active.is_some());
                    heartbeat = true;
                } else {
                    peer.send(Channel::Heartbeat, 2, &[]).await.unwrap();
                }
                continue;
            }
            let kind = frame.message_type;
            match decode_business(frame, peer.peer().binary_file_chunks).unwrap() {
                BusinessMessage::Clipboard(ClipboardMessage::FileOffer { offer_id, .. }) => {
                    assert_eq!(id, offer_id);
                    send_message(
                        &mut peer,
                        Channel::Clipboard,
                        BusinessMessage::Clipboard(ClipboardMessage::FileRequest {
                            offer_id,
                            paste_after: true,
                        }),
                    )
                    .await;
                }
                BusinessMessage::File(FileMessage::Begin {
                    total_size,
                    transfer_id,
                    ..
                }) => {
                    assert_eq!(total_size, size);
                    active = Some(transfer_id);
                }
                BusinessMessage::File(FileMessage::Chunk {
                    data,
                    offset: start,
                    ..
                }) => {
                    assert_eq!(kind, freesync_session::BINARY_FILE_CHUNK);
                    assert_eq!(start, offset);
                    assert!(!cancelled && data.len() <= 64 * 1024);
                    if offset == 0 {
                        sessions
                            .send(&sender_id, SessionCommand::Input(release.clone()))
                            .await
                            .unwrap();
                        peer.send(Channel::Heartbeat, 1, &[]).await.unwrap();
                        let (next, kind) =
                            offers.register_local_clipboard(ClipboardContent::Text("new".into()));
                        sessions.broadcast_clipboard_offer(next, kind).await;
                    }
                    offset += data.len() as u64;
                    if key && heartbeat {
                        send_message(
                            &mut peer,
                            Channel::File,
                            BusinessMessage::File(FileMessage::Cancel {
                                transfer_id: active.clone().unwrap(),
                                reason: "user cancelled".into(),
                            }),
                        )
                        .await;
                        key = false;
                    }
                }
                BusinessMessage::Input(input) => {
                    assert_eq!(input, release);
                    assert!(offset > 0);
                    key = true;
                }
                BusinessMessage::File(FileMessage::Cancel { transfer_id, .. }) => {
                    assert_eq!(Some(transfer_id), active);
                    assert!(heartbeat && offset < size);
                    cancelled = true;
                }
                BusinessMessage::Clipboard(ClipboardMessage::TextOffer { preview, .. }) => {
                    assert!(cancelled);
                    assert_eq!(preview, "new");
                    break;
                }
                unexpected => panic!("unexpected frame {unexpected:?}"),
            }
        }
    })
    .await
    .expect("release, heartbeat or cancellation starved behind file data");
    let history = source_core.transfer_tracker().all();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].state, TransferState::Cancelled);
    assert!(history[0].completed_bytes > 0 && history[0].completed_bytes < size);
    drop(peer);
    task.await.unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn simultaneous_pastes_progress_both_ways_and_local_copy_takes_precedence() {
    let directory = std::env::temp_dir().join(format!("freesync-duplex-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let (client, server, a_trust, b_trust, address) = tls_pair(&directory).await;
    let mut peers = Vec::new();
    let mut tasks = Vec::new();
    let bytes = (2 * 1024 * 1024) + 17;
    for (session, trust, name, fill) in [(client, a_trust, "a", 234), (server, b_trust, "b", 123)] {
        let sessions = Arc::new(SessionRegistry::new());
        let offers = Arc::new(FileOfferStore::new());
        let state = Arc::new(ClipboardSyncState::default());
        let input = Arc::new(PasteInput::default());
        let core = Arc::new(
            FreeSyncCore::new(
                PlatformServices {
                    input: input.clone(),
                    filesystem: Arc::new(MockFilesystemAdapter::new(directory.join(name))),
                    ..PlatformServices::mock()
                },
                name.into(),
            )
            .unwrap(),
        );
        let transfers = core.default_transfer_directory().unwrap();
        let source = directory.join(format!("{name}.bin"));
        std::fs::write(&source, vec![fill; bytes]).unwrap();
        let (id, kind) = offers.register_local(vec![ClipboardFile {
            path: source,
            name: format!("{name}.bin"),
            size: bytes as u64,
        }]);
        tasks.push(tokio::spawn(run_authenticated_session(
            session,
            address,
            core.clone(),
            trust,
            sessions.clone(),
            state.clone(),
            offers.clone(),
        )));
        wait_for(|| !sessions.all().is_empty()).await;
        sessions.broadcast_clipboard_offer(id, kind).await;
        peers.push((sessions, offers, state, core, input, transfers));
    }
    for (sessions, offers, ..) in &peers {
        wait_for(|| !offers.remote_offers().is_empty()).await;
        let offer = offers.remote_clipboard_offers().pop().unwrap();
        sessions
            .send(
                &offer.session_id.clone(),
                request_command_for_offer(offer, true),
            )
            .await
            .unwrap();
    }
    // A pair of writers that each await their whole upload before reading
    // would deadlock here once the two socket buffers were filled.
    tokio::time::timeout(Duration::from_secs(10), async {
        while !peers.iter().all(|(_, _, _, _, _, transfers)| {
            std::fs::read_dir(transfers)
                .unwrap()
                .flatten()
                .any(|entry| entry.file_name().to_string_lossy().ends_with(".part"))
        }) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both peers should receive concurrently");
    let (_, offers, state, core, input, transfers) = &peers[0];
    let local = ClipboardContent::Text("copied during transfer".into());
    core.write_clipboard(local.clone()).unwrap();
    assert_eq!(state.poll(core, offers), Some(local.clone()));
    let (new_id, _) = offers.register_local_clipboard(local.clone());
    wait_for(|| {
        peers
            .iter()
            .all(|(_, offers, ..)| offers.remote_offers().is_empty())
    })
    .await;
    assert!(peers.iter().all(|(sessions, ..)| sessions.all().len() == 1));
    assert_eq!(core.read_clipboard().unwrap(), Some(local));
    assert!(offers.local_clipboard(&new_id).is_some());
    assert_eq!(input.replays.load(Ordering::Relaxed), 0);
    assert_eq!(std::fs::read_dir(transfers).unwrap().count(), 0);
    let (_, _, _, core, input, _) = &peers[1];
    assert_eq!(input.replays.load(Ordering::Relaxed), 1);
    let Some(ClipboardContent::Files(files)) = core.read_clipboard().unwrap() else {
        panic!("opposite paste was interrupted");
    };
    assert_eq!(std::fs::read(&files[0].path).unwrap(), vec![234; bytes]);
    for task in tasks {
        task.abort();
        let _ = task.await;
    }
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn only_negotiated_file_chunks_use_binary_and_offsets_stay_u64() {
    let id = uuid::Uuid::new_v4();
    let offset = (1u64 << 32) + 7;
    let message = BusinessMessage::File(FileMessage::Chunk {
        transfer_id: id.to_string(),
        offset,
        data: vec![255; freesync_session::FILE_CHUNK_BYTES],
    });
    let make_frame = |message: &BusinessMessage, negotiated| {
        let mut payload = Vec::new();
        let (channel, message_type) =
            outbound::encode_business(message, negotiated, &mut payload).unwrap();
        SessionFrame {
            channel,
            message_type,
            payload,
            sequence: 7,
        }
    };
    let old = make_frame(&message, false);
    assert_eq!(old.message_type, 1);
    assert_eq!(old.payload, serde_json::to_vec(&message).unwrap());
    assert_eq!(decode_business(old.clone(), false).unwrap(), message);
    assert_eq!(decode_business(old, true).unwrap(), message);

    let mut next = make_frame(&message, true);
    assert_eq!(next.channel, Channel::File);
    assert_eq!(next.message_type, freesync_session::BINARY_FILE_CHUNK);
    assert_eq!(next.payload.len(), freesync_session::FILE_CHUNK_BYTES + 24);
    assert_eq!(&next.payload[..16], id.as_bytes());
    assert_eq!(&next.payload[16..24], &offset.to_be_bytes());
    assert!(decode_business(next.clone(), false).is_err());
    assert_eq!(decode_business(next.clone(), true).unwrap(), message);
    next.channel = Channel::Clipboard;
    assert!(decode_business(next, true).is_err());
    for msg in [
        BusinessMessage::File(FileMessage::End {
            transfer_id: id.to_string(),
        }),
        BusinessMessage::Control(ControlMessage::Ping),
        BusinessMessage::Input(InputMessage::Key {
            key: "Control".into(),
            pressed: false,
        }),
        BusinessMessage::Clipboard(ClipboardMessage::FileRequest {
            offer_id: "offer".into(),
            paste_after: true,
        }),
    ] {
        assert_eq!(make_frame(&msg, true), make_frame(&msg, false));
    }
}

// On Unix an open staging file can be unlinked. Force a publication failure
// after a valid End and verify the exact same authenticated session still
// handles control traffic and the next paste.
#[cfg(unix)]
#[tokio::test]
async fn local_publication_failure_keeps_authenticated_session_and_next_paste() {
    let directory = std::env::temp_dir().join(format!("freesync-failure-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let (mut peer, target, _, trust, address) = tls_pair(&directory).await;
    let sessions = Arc::new(SessionRegistry::new());
    let offers = Arc::new(FileOfferStore::new());
    let core = Arc::new(
        FreeSyncCore::new(
            PlatformServices {
                filesystem: Arc::new(MockFilesystemAdapter::new(directory.clone())),
                ..PlatformServices::mock()
            },
            "Target".into(),
        )
        .unwrap(),
    );
    let transfers = core.default_transfer_directory().unwrap();
    let session = target.peer().session_id.clone();
    let task = tokio::spawn(run_authenticated_session(
        target,
        address,
        core.clone(),
        trust,
        sessions.clone(),
        Arc::default(),
        offers.clone(),
    ));
    wait_for(|| !sessions.all().is_empty()).await;
    for id in ["fail", "retry"] {
        send_message(
            &mut peer,
            Channel::Clipboard,
            BusinessMessage::Clipboard(ClipboardMessage::FileOffer {
                offer_id: id.into(),
                files: vec![ClipboardFilePreview {
                    name: "file.bin".into(),
                    size: 0,
                }],
            }),
        )
        .await;
        wait_for(|| !offers.remote_offers().is_empty()).await;
        sessions
            .send(
                &session,
                SessionCommand::RequestFileOffer {
                    offer_id: id.into(),
                    paste_after: false,
                },
            )
            .await
            .unwrap();
        wait_for(|| offers.requested_offer(&session, id, false).is_some()).await;
        send_message(
            &mut peer,
            Channel::File,
            BusinessMessage::File(FileMessage::Begin {
                transfer_id: id.into(),
                file_name: "file.bin".into(),
                total_size: 0,
                offer_id: Some(id.into()),
                file_index: 0,
                file_count: 1,
                paste_after: false,
            }),
        )
        .await;
        let staged = transfers.join(format!(".freesync-{id}.part"));
        wait_for(|| staged.exists()).await;
        if id == "fail" {
            std::fs::remove_file(staged).unwrap();
        }
        send_message(
            &mut peer,
            Channel::File,
            BusinessMessage::File(FileMessage::End {
                transfer_id: id.into(),
            }),
        )
        .await;
        wait_for(|| offers.remote_offers().is_empty()).await;
        assert_eq!(sessions.all()[0].session_id, session);
        if id == "fail" {
            let entry = core
                .transfer_tracker()
                .all()
                .into_iter()
                .find(|item| item.transfer_id == id)
                .unwrap();
            assert_eq!(entry.state, TransferState::Failed);
            assert!(entry.error.is_some());
            assert!(core.read_clipboard().unwrap().is_none());
            assert_eq!(std::fs::read_dir(&transfers).unwrap().count(), 0);
            peer.send(Channel::Heartbeat, 1, &[]).await.unwrap();
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let frame = peer.receive().await.unwrap();
                    if frame.channel == Channel::Heartbeat && frame.message_type == 2 {
                        break;
                    }
                }
            })
            .await
            .unwrap();
        } else {
            let entry = core
                .transfer_tracker()
                .all()
                .into_iter()
                .find(|item| item.transfer_id == id)
                .unwrap();
            assert_eq!(entry.state, TransferState::Ready);
            let Some(ClipboardContent::Files(files)) = core.read_clipboard().unwrap() else {
                panic!("retry did not reach clipboard");
            };
            assert_eq!(files[0].path, transfers.join("file.bin"));
            assert!(files[0].path.exists());
        }
    }
    drop(peer);
    task.await.unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn user_cancels_incoming_transfer_and_late_frames_do_not_break_the_next_transfer() {
    let directory = std::env::temp_dir().join(format!("freesync-cancel-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let (mut peer, target, _, trust, address) = tls_pair(&directory).await;
    let sessions = Arc::new(SessionRegistry::new());
    let offers = Arc::new(FileOfferStore::new());
    let core = Arc::new(
        FreeSyncCore::new(
            PlatformServices {
                filesystem: Arc::new(MockFilesystemAdapter::new(directory.clone())),
                ..PlatformServices::mock()
            },
            "Target".into(),
        )
        .unwrap(),
    );
    let transfers = core.default_transfer_directory().unwrap();
    let session = target.peer().session_id.clone();
    let task = tokio::spawn(run_authenticated_session(
        target,
        address,
        core.clone(),
        trust,
        sessions.clone(),
        Arc::default(),
        offers,
    ));
    wait_for(|| !sessions.all().is_empty()).await;
    for id in ["cancelled", "retry"] {
        send_message(
            &mut peer,
            Channel::File,
            BusinessMessage::File(FileMessage::Begin {
                transfer_id: id.into(),
                file_name: format!("{id}.bin"),
                total_size: 4,
                offer_id: None,
                file_index: 0,
                file_count: 1,
                paste_after: false,
            }),
        )
        .await;
        let part = transfers.join(format!(".freesync-{id}.part"));
        wait_for(|| part.exists()).await;
        if id == "cancelled" {
            assert!(
                activity::request_cancel(
                    &sessions,
                    &session,
                    id.into(),
                    TransferDirection::Outgoing
                )
                .await
                .is_err()
            );
            activity::request_cancel(&sessions, &session, id.into(), TransferDirection::Incoming)
                .await
                .unwrap();
            assert!(!part.exists());
            assert_eq!(
                core.transfer_tracker().all()[0].state,
                TransferState::Cancelled
            );
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let frame = peer.receive().await.unwrap();
                    if frame.channel == Channel::Heartbeat {
                        if frame.message_type == 1 {
                            peer.send(Channel::Heartbeat, 2, &[]).await.unwrap();
                        }
                        continue;
                    }
                    if matches!(decode_business(frame, peer.peer().binary_file_chunks).unwrap(),
                        BusinessMessage::File(FileMessage::Cancel { transfer_id, .. }) if transfer_id == id
                    ) {
                        break;
                    }
                }
            }).await.unwrap();
        }
        // Bytes already queued on the sender may arrive after cancellation.
        send_message(
            &mut peer,
            Channel::File,
            BusinessMessage::File(FileMessage::Chunk {
                transfer_id: id.into(),
                offset: 0,
                data: b"data".to_vec(),
            }),
        )
        .await;
        send_message(
            &mut peer,
            Channel::File,
            BusinessMessage::File(FileMessage::End {
                transfer_id: id.into(),
            }),
        )
        .await;
        if id == "retry" {
            wait_for(|| {
                core.transfer_tracker()
                    .all()
                    .iter()
                    .any(|item| item.transfer_id == id && item.state == TransferState::Completed)
            })
            .await;
            assert_eq!(std::fs::read(transfers.join("retry.bin")).unwrap(), b"data");
            assert!(
                activity::request_cancel(
                    &sessions,
                    &session,
                    id.into(),
                    TransferDirection::Incoming
                )
                .await
                .unwrap_err()
                .contains("传输已结束")
            );
        }
    }
    assert_eq!(sessions.all().len(), 1);
    assert!(!transfers.join("cancelled.bin").exists());
    assert_eq!(std::fs::read_dir(&transfers).unwrap().count(), 1);
    drop(peer);
    task.await.unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}
