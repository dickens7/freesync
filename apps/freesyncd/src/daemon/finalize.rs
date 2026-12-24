//! Own received files until the entire paste is safely published. Flushes,
//! publication and Windows sharing-violation waits run off the session task.
use super::*;
use freesync_protocol::{TransferDirection, TransferState};

use tokio::task::JoinSet;

const PUBLISH_LIMIT: Duration = Duration::from_secs(6);
const CLEANUP_LIMIT: Duration = Duration::from_secs(15);

fn sharing_violation(error: &io::Error) -> bool {
    // ERROR_SHARING_VIOLATION and ERROR_LOCK_VIOLATION. Do not retry EPIPE
    // (also 32) on Unix or unrelated permission / disk errors on Windows.
    cfg!(any(windows, test)) && matches!(error.raw_os_error(), Some(32 | 33))
}

fn retry_locked(limit: Duration, mut operation: impl FnMut() -> io::Result<()>) -> io::Result<()> {
    let start = Instant::now();
    let mut delay = Duration::from_millis(20);
    loop {
        match operation() {
            Err(error) if sharing_violation(&error) && start.elapsed() < limit => {
                std::thread::sleep(delay.min(limit.saturating_sub(start.elapsed())));
                delay = (delay * 2).min(Duration::from_millis(400));
            }
            result => return result,
        }
    }
}

fn cleanup(path: &Path) {
    let Err(error) = std::fs::remove_file(path) else {
        return;
    };
    if error.kind() == io::ErrorKind::NotFound {
        return;
    }
    if sharing_violation(&error)
        && let Ok(runtime) = tokio::runtime::Handle::try_current()
    {
        let path = path.to_owned();
        runtime.spawn_blocking(move || {
            if let Err(error) = retry_locked(CLEANUP_LIMIT, || std::fs::remove_file(&path))
                && error.kind() != io::ErrorKind::NotFound
            {
                warn!(%error, "remove locked transfer failed after retry");
            }
        });
    } else {
        warn!(%error, "remove temporary transfer failed");
    }
}

// A cancelled job, a failed sibling, or a closed session must not leave
// either a .part or an already-renamed member of an unpublished batch.
impl Drop for IncomingFile {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.retained {
            cleanup(&self.temporary_path);
        }
    }
}

// Same-directory hard links publish the complete file atomically without
// replacing a name another session or the user created since our check.
// Removing the staging name does not copy the data or affect the new name.
// There is no portable atomic no-replace rename in std. A check followed by
// rename can overwrite a name created between those operations on Unix. Keep
// the staging file private and report unsupported filesystems instead.
pub(super) fn publish_no_replace(src: &Path, dest: &Path) -> io::Result<()> {
    publish_with_link(src, dest, |src, dest| std::fs::hard_link(src, dest))
}

fn publish_with_link(
    src: &Path,
    dest: &Path,
    link: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    match link(src, dest) {
        Ok(()) => {
            cleanup(src);
            Ok(())
        }
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::Unsupported | io::ErrorKind::CrossesDevices
            ) =>
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!("接收目录不支持安全发布文件，请改用本机 APFS 或 NTFS 目录：{error}"),
            ))
        }
        Err(error) => Err(error),
    }
}

impl IncomingFile {
    fn finalize(
        &mut self,
        limit: Duration,
        publish_file: &mut impl FnMut(&Path, &Path) -> io::Result<()>,
    ) -> Result<(), String> {
        let mut file = self.file.take().expect("transfer finalized only once");
        file.flush()
            .map_err(|error| format!("flush file failed: {error}"))?;
        file.sync_all()
            .map_err(|error| format!("sync file failed: {error}"))?;
        drop(file);
        if self.image.is_none() {
            // A second file in this batch may have the same basename.
            let directory = self.path.parent().ok_or("missing transfer directory")?;
            let name = self
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or("missing transfer name")?;
            let started = Instant::now();
            for _ in 0..32 {
                let path = unique_transfer_path(directory, name)?;
                match retry_locked(limit.saturating_sub(started.elapsed()), || {
                    publish_file(&self.temporary_path, &path)
                }) {
                    Ok(()) => {
                        self.temporary_path = path;
                        return Ok(());
                    }
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(error) => return Err(format!("finalize file failed: {error}")),
                }
            }
            return Err("too many concurrent file name conflicts".into());
        }
        Ok(())
    }
}

pub(super) struct Finalized {
    files: Vec<IncomingFile>,
    error: Option<String>,
}

impl Finalized {
    fn set_state(
        &self,
        core: &FreeSyncCore,
        session: &str,
        state: TransferState,
        error: Option<String>,
    ) {
        let tracker = core.transfer_tracker();
        for file in &self.files {
            tracker.set_state(
                session,
                &file.transfer_id,
                TransferDirection::Incoming,
                state.clone(),
                error.clone(),
            );
        }
    }

    pub(super) fn run(
        mut files: Vec<IncomingFile>,
        limit: Duration,
        mut publish_file: impl FnMut(&Path, &Path) -> io::Result<()>,
    ) -> Self {
        let error = files
            .iter_mut()
            .try_for_each(|f| f.finalize(limit, &mut publish_file))
            .err();
        Self { files, error }
    }

    pub(super) fn publish(
        mut self,
        core: &FreeSyncCore,
        clipboard: &ClipboardSyncState,
        offers: &FileOfferStore,
        session_id: &str,
    ) {
        let first = &self.files[0];
        let offer = first.clipboard_offer_id();
        let history = core.transfer_tracker().all();
        if self.files.iter().any(|file| {
            history.iter().any(|item| {
                item.session_id == session_id
                    && item.transfer_id == file.transfer_id
                    && item.direction == TransferDirection::Incoming
                    && item.state == TransferState::Cancelled
            })
        }) {
            self.set_state(
                core,
                session_id,
                TransferState::Cancelled,
                Some("用户已取消传输".into()),
            );
            return;
        }
        if let Some(error) = &self.error {
            warn!(%error, "file batch failed, keeping session open");
            self.set_state(core, session_id, TransferState::Failed, Some(error.clone()));
            if let Some(id) = offer {
                offers.remove_remote_offer(id, session_id);
            }
            return;
        }
        if let Some(id) = offer {
            if offers
                .requested_offer(session_id, id, first.paste_after)
                .is_none()
            {
                self.set_state(
                    core,
                    session_id,
                    TransferState::Cancelled,
                    Some("本机内容已改变或请求已取消".into()),
                );
                return;
            }
            let content = if let Some(image) = &first.image {
                ClipboardContent::ImageFile {
                    mime_type: image.mime_type.clone(),
                    path: first.temporary_path.clone(),
                    size: first.total_size,
                }
            } else {
                ClipboardContent::Files(
                    self.files
                        .iter()
                        .map(|f| ClipboardFile {
                            path: f.temporary_path.clone(),
                            name: f
                                .temporary_path
                                .file_name()
                                .expect("validated transfer name")
                                .to_string_lossy()
                                .into_owned(),
                            size: f.total_size,
                        })
                        .collect(),
                )
            };
            match clipboard.finish_paste(core, offers, session_id, id, content) {
                Ok(true) => {}
                Ok(false) => {
                    self.set_state(
                        core,
                        session_id,
                        TransferState::Cancelled,
                        Some("本机内容或粘贴目标已改变，已取消旧请求".into()),
                    );
                    return;
                }
                Err(error) => {
                    warn!(%error, "clipboard delivery failed, keeping session open");
                    self.set_state(core, session_id, TransferState::Failed, Some(error));
                    return;
                }
            }
        }
        self.set_state(
            core,
            session_id,
            if offer.is_some() {
                TransferState::Ready
            } else {
                TransferState::Completed
            },
            None,
        );
        for file in &mut self.files {
            file.retained = file.image.is_none();
        }
    }
}

#[derive(Default)]
pub(super) struct Batches {
    pub staged: HashMap<String, Vec<IncomingFile>>,
    pub jobs: JoinSet<Finalized>,
    // One authenticated clipboard request is active per session. Keep its
    // transfer IDs until publication, so late cancellation can still win.
    pub pending: HashMap<String, String>,
    cancelled_offers: std::collections::VecDeque<String>,
    cancelled_transfers: std::collections::VecDeque<String>,
}

impl Batches {
    fn remember(entries: &mut std::collections::VecDeque<String>, id: &str) {
        if !entries.iter().any(|entry| entry == id) {
            if entries.len() >= 128 {
                entries.pop_front();
            }
            entries.push_back(id.to_owned());
        }
    }

    pub fn remember_cancelled_offer(&mut self, id: &str) {
        Self::remember(&mut self.cancelled_offers, id);
    }

    pub fn remember_cancelled_transfer(&mut self, id: &str) {
        Self::remember(&mut self.cancelled_transfers, id);
    }

    pub fn ignores_cancelled(&mut self, message: &FileMessage) -> bool {
        let (id, offer) = match message {
            FileMessage::Begin {
                transfer_id,
                offer_id,
                ..
            } => (transfer_id, offer_id.as_deref()),
            FileMessage::ImageBegin {
                transfer_id,
                content_id,
                ..
            } => (transfer_id, Some(content_id.as_str())),
            FileMessage::Chunk { transfer_id, .. } | FileMessage::End { transfer_id } => {
                (transfer_id, None)
            }
            FileMessage::Cancel { .. } => return false,
        };
        if offer.is_some_and(|offer| self.cancelled_offers.iter().any(|entry| entry == offer)) {
            self.remember_cancelled_transfer(id);
        }
        self.cancelled_transfers.iter().any(|entry| entry == id)
    }

    pub fn stage(&mut self, file: IncomingFile) -> Result<(), String> {
        let files = if let Some(id) = file.offer_id.clone() {
            let group = self.staged.entry(id.clone()).or_default();
            let count = file.file_count as usize;
            group.push(file);
            if group.len() < count {
                return Ok(());
            }
            let mut group = self.staged.remove(&id).expect("staged group");
            group.sort_by_key(|f| f.file_index);
            group
        } else {
            vec![file]
        };
        if self.jobs.len() >= 16 {
            return Err("too many unfinished transfer batches".into());
        }
        for file in &files {
            if let Some(id) = file.clipboard_offer_id() {
                self.pending.insert(file.transfer_id.clone(), id.to_owned());
            }
        }
        self.jobs
            .spawn_blocking(move || Finalized::run(files, PUBLISH_LIMIT, publish_no_replace));
        Ok(())
    }

    pub fn complete(
        &mut self,
        batch: Finalized,
        core: &FreeSyncCore,
        clipboard: &ClipboardSyncState,
        offers: &FileOfferStore,
        session_id: &str,
    ) {
        for file in &batch.files {
            self.pending.remove(&file.transfer_id);
        }
        if batch.files.iter().any(|file| {
            self.cancelled_transfers
                .iter()
                .any(|id| id == &file.transfer_id)
                || file
                    .clipboard_offer_id()
                    .is_some_and(|offer| self.cancelled_offers.iter().any(|id| id == offer))
        }) {
            batch.set_state(
                core,
                session_id,
                TransferState::Cancelled,
                Some("用户已取消传输".into()),
            );
            return;
        }
        batch.publish(core, clipboard, offers, session_id);
    }

    pub async fn drain(
        &mut self,
        core: &FreeSyncCore,
        clipboard: &ClipboardSyncState,
        offers: &FileOfferStore,
        session_id: &str,
    ) {
        while let Some(result) = self.jobs.join_next().await {
            match result {
                Ok(batch) => self.complete(batch, core, clipboard, offers, session_id),
                Err(error) => warn!(%error, "file finalization worker failed during shutdown"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder() -> PathBuf {
        let path = std::env::temp_dir().join(format!("freesync-finalize-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&path).unwrap();
        path
    }

    fn received(directory: &Path, name: &str) -> IncomingFile {
        let id = uuid::Uuid::new_v4().to_string();
        let temporary_path = directory.join(format!(".freesync-{id}.part"));
        let mut file = File::create_new(&temporary_path).unwrap();
        file.write_all(b"data").unwrap();
        IncomingFile {
            transfer_id: id,
            retained: false,
            path: directory.join(name),
            temporary_path,
            total_size: 4,
            received_size: 4,
            file: Some(file),
            offer_id: None,
            file_index: 0,
            file_count: 1,
            paste_after: false,
            image: None,
        }
    }

    #[test]
    fn simultaneous_publications_and_late_local_name_conflict_never_overwrite() {
        let dir = folder();
        let first = received(&dir, "shared.bin");
        let second = received(&dir, "shared.bin");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let tasks = [first, second]
            .into_iter()
            .enumerate()
            .map(|(index, file)| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let mut first_attempt = true;
                    Finalized::run(vec![file], Duration::ZERO, |src, dest| {
                        if first_attempt {
                            // Both workers have already selected the same vacant path.
                            barrier.wait();
                            if index == 0 {
                                std::fs::write(dest, b"local").unwrap();
                            }
                            barrier.wait();
                            first_attempt = false;
                        }
                        publish_no_replace(src, dest)
                    })
                })
            })
            .collect::<Vec<_>>();
        let batches = tasks
            .into_iter()
            .map(|job| job.join().unwrap())
            .collect::<Vec<_>>();
        assert!(batches.iter().all(|batch| batch.error.is_none()));
        assert_eq!(std::fs::read(dir.join("shared.bin")).unwrap(), b"local");
        assert_eq!(std::fs::read(dir.join("shared (1).bin")).unwrap(), b"data");
        assert_eq!(std::fs::read(dir.join("shared (2).bin")).unwrap(), b"data");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 3);
        drop(batches);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn unsupported_atomic_publication_keeps_staging_private_and_preserves_existing_files() {
        let dir = folder();
        let src = dir.join(".freesync-staged.part");
        let vacant = dir.join("new.bin");
        let occupied = dir.join("existing.bin");
        std::fs::write(&src, b"complete transfer").unwrap();
        std::fs::write(&occupied, b"local content").unwrap();
        for dest in [&vacant, &occupied] {
            let error = publish_with_link(&src, dest, |_, _| {
                Err(io::Error::new(io::ErrorKind::Unsupported, "no hard links"))
            })
            .unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
            assert!(error.to_string().contains("APFS"));
            assert_eq!(std::fs::read(&src).unwrap(), b"complete transfer");
            assert!(!vacant.exists());
            assert_eq!(std::fs::read(&occupied).unwrap(), b"local content");
        }
        let error = publish_no_replace(&src, &occupied).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&occupied).unwrap(), b"local content");
        assert_eq!(std::fs::read(&src).unwrap(), b"complete transfer");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn transient_share_lock_wait_does_not_stall_session_task() {
        let dir = folder();
        let file = received(&dir, "result.bin");
        let (signal, first_attempt) = tokio::sync::oneshot::channel();
        let (unlock, release) = std::sync::mpsc::channel();
        let mut signal = Some(signal);
        let worker = tokio::task::spawn_blocking(move || {
            Finalized::run(vec![file], Duration::from_secs(2), |src, dest| {
                if let Some(sender) = signal.take() {
                    sender.send(()).unwrap();
                    return Err(io::Error::from_raw_os_error(32));
                }
                if release.try_recv().is_err() {
                    return Err(io::Error::from_raw_os_error(33));
                }
                publish_no_replace(src, dest)
            })
        });
        first_attempt.await.unwrap();
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(!worker.is_finished());
        unlock.send(()).unwrap();
        let batch = worker.await.unwrap();
        assert!(batch.error.is_none());
        assert_eq!(std::fs::read(dir.join("result.bin")).unwrap(), b"data");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        drop(batch);
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn timeout_rolls_back_entire_batch_and_preserves_next_preview() {
        let dir = folder();
        let mut a = received(&dir, "a.bin");
        let mut b = received(&dir, "b.bin");
        let offers = FileOfferStore::new();
        let core = FreeSyncCore::new(PlatformServices::mock(), "test".into()).unwrap();
        let local = ClipboardContent::Text("existing".into());
        core.write_clipboard(local.clone()).unwrap();
        let preview = [&mut a, &mut b]
            .into_iter()
            .enumerate()
            .map(|(index, file)| {
                file.offer_id = Some("first".into());
                file.file_index = index as u32;
                file.file_count = 2;
                ClipboardFilePreview {
                    name: file.path.file_name().unwrap().to_string_lossy().into(),
                    size: file.total_size,
                }
            })
            .collect::<Vec<_>>();
        offers.register_remote(
            "first".into(),
            "session".into(),
            "peer".into(),
            preview.clone(),
        );
        assert!(offers.begin_request("session", "first", PasteRequest::capture(&core, false)));
        offers.register_remote("next".into(), "session".into(), "peer".into(), preview);
        let mut attempts = 0;
        let batch = Finalized::run(vec![a, b], Duration::from_millis(25), |src, dest| {
            if dest.ends_with("b.bin") {
                attempts += 1;
                return Err(io::Error::from_raw_os_error(32));
            }
            publish_no_replace(src, dest)
        });
        assert!(attempts > 1 && batch.error.is_some());
        batch.publish(&core, &ClipboardSyncState::default(), &offers, "session");
        assert_eq!(core.read_clipboard().unwrap(), Some(local));
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        assert!(offers.begin_request("session", "next", PasteRequest::capture(&core, false)));
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn cancel_wins_after_atomic_publication_and_before_delivery() {
        let dir = folder();
        let file = received(&dir, "cancelled.bin");
        let id = file.transfer_id.clone();
        let core = FreeSyncCore::new(PlatformServices::mock(), "Target".into()).unwrap();
        core.transfer_tracker()
            .start(freesync_protocol::TransferInfo {
                transfer_id: id.clone(),
                session_id: "session".into(),
                device_name: "Peer".into(),
                name: "cancelled.bin".into(),
                direction: TransferDirection::Incoming,
                total_bytes: 4,
                completed_bytes: 4,
                state: TransferState::Preparing,
                error: None,
            })
            .unwrap();
        let batch = Finalized::run(vec![file], Duration::ZERO, publish_no_replace);
        assert!(dir.join("cancelled.bin").exists());
        let mut batches = Batches::default();
        batches.remember_cancelled_transfer(&id);
        core.transfer_tracker().set_state(
            "session",
            &id,
            TransferDirection::Incoming,
            TransferState::Cancelled,
            Some("用户已取消传输".into()),
        );
        batches.complete(
            batch,
            &core,
            &ClipboardSyncState::default(),
            &FileOfferStore::new(),
            "session",
        );
        assert!(!dir.join("cancelled.bin").exists());
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
        assert_eq!(core.read_clipboard().unwrap(), None);
        assert_eq!(
            core.transfer_tracker().all()[0].state,
            TransferState::Cancelled
        );
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn cancelled_clipboard_batches_ignore_late_siblings_and_their_remaining_frames() {
        let mut batches = Batches::default();
        batches.remember_cancelled_offer("cancelled-offer");
        assert!(batches.ignores_cancelled(&FileMessage::Begin {
            transfer_id: "late-sibling".into(),
            file_name: "late.bin".into(),
            total_size: 4,
            offer_id: Some("cancelled-offer".into()),
            file_index: 1,
            file_count: 2,
            paste_after: false,
        }));
        assert!(batches.ignores_cancelled(&FileMessage::Chunk {
            transfer_id: "late-sibling".into(),
            offset: 0,
            data: b"data".to_vec(),
        }));
        assert!(batches.ignores_cancelled(&FileMessage::End {
            transfer_id: "late-sibling".into(),
        }));
        assert!(!batches.ignores_cancelled(&FileMessage::Begin {
            transfer_id: "next".into(),
            file_name: "next.bin".into(),
            total_size: 4,
            offer_id: Some("next-offer".into()),
            file_index: 0,
            file_count: 1,
            paste_after: false,
        }));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_real_sharing_lock_is_released_then_part_is_cleaned() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = folder();
        let file = received(&dir, "result.bin");
        let part = file.temporary_path.clone();
        // A scanner permits reading/writing but does not share DELETE access.
        let lock = OpenOptions::new()
            .read(true)
            .share_mode(0x1 | 0x2)
            .open(&part)
            .unwrap();
        assert_eq!(
            std::fs::remove_file(&part).unwrap_err().raw_os_error(),
            Some(32)
        );
        let worker = tokio::task::spawn_blocking(move || {
            Finalized::run(vec![file], Duration::from_secs(3), publish_no_replace)
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        drop(lock);
        let batch = worker.await.unwrap();
        assert!(batch.error.is_none(), "{:?}", batch.error);
        assert_eq!(std::fs::read(dir.join("result.bin")).unwrap(), b"data");
        tokio::time::timeout(Duration::from_secs(3), async {
            while part.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        drop(batch);
        std::fs::remove_dir(dir).unwrap();
    }
}
