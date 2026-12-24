//! A single v5 writer, with one bounded bulk producer per session. The reader
//! never awaits a write, even when both peers are pasting large files.
use super::*;
use freesync_core::TransferTracker;
use freesync_protocol::{TransferDirection, TransferInfo, TransferState};
use freesync_session::{
    BINARY_FILE_CHUNK, FILE_CHUNK_BYTES as CHUNK_SIZE, SessionPeer, SessionWriter,
    encode_file_chunk,
};
use std::collections::VecDeque;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::watch;

const CANCELLED_LOCALLY: &str = "用户已取消传输";
const CANCELLED_BY_PEER: &str = "对端已取消传输";

enum Frame {
    Heartbeat(u8),
    Business(BusinessMessage),
}

enum Upload {
    File {
        id: String,
        path: PathBuf,
        total_bytes: u64,
    },
    Reply {
        offer_id: String,
        content: Arc<LocalContent>,
        paste_after: bool,
    },
}

#[derive(Clone)]
struct Activity {
    tracker: Arc<TransferTracker>,
    peer: SessionPeer,
    // Keep cancellation visible to the producer and writer even after the UI
    // history evicts its row. At most five uploads can be in flight here.
    cancelled: Arc<Mutex<VecDeque<String>>>,
    offers: Arc<Mutex<VecDeque<(String, String)>>>,
}

impl Activity {
    fn cancel_local(&self, id: &str) {
        if let Some(offer) = self.offer_for(id) {
            self.remember_cancelled(&offer);
        }
        self.remember_cancelled(id);
    }

    fn remember_cancelled(&self, id: &str) {
        let mut cancelled = self.cancelled.lock().unwrap_or_else(|p| p.into_inner());
        if !cancelled.iter().any(|entry| entry == id) {
            if cancelled.len() >= 128 {
                cancelled.pop_front();
            }
            cancelled.push_back(id.to_owned());
        }
    }

    fn link_offer(&self, id: &str, offer: &str) {
        let mut offers = self.offers.lock().unwrap_or_else(|p| p.into_inner());
        if offers.len() >= 128 {
            offers.pop_front();
        }
        offers.push_back((id.to_owned(), offer.to_owned()));
    }

    fn offer_for(&self, id: &str) -> Option<String> {
        self.offers
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .find_map(|(transfer, offer)| (transfer == id).then(|| offer.clone()))
    }

    fn is_cancelled(&self, id: &str) -> bool {
        self.cancelled
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .any(|entry| entry == id)
    }

    fn suppress(&self, message: &BusinessMessage) -> bool {
        let id = match message {
            BusinessMessage::File(
                FileMessage::Begin { transfer_id, .. }
                | FileMessage::ImageBegin { transfer_id, .. }
                | FileMessage::Chunk { transfer_id, .. }
                | FileMessage::End { transfer_id },
            ) => transfer_id,
            BusinessMessage::Clipboard(ClipboardMessage::Text { content_id, .. }) => content_id,
            _ => return false,
        };
        self.is_cancelled(id)
            || self
                .offer_for(id)
                .is_some_and(|offer| self.is_cancelled(&offer))
    }

    fn fail_pending(&self, error: &str) {
        for item in self.tracker.all().into_iter().filter(|item| {
            item.session_id == self.peer.session_id && item.direction == TransferDirection::Outgoing
        }) {
            self.state(
                &item.transfer_id,
                TransferState::Failed,
                Some(error.to_owned()),
            );
        }
    }

    fn start(
        &self,
        id: &str,
        name: String,
        total: u64,
        state: TransferState,
    ) -> Result<(), String> {
        self.tracker.start(TransferInfo {
            transfer_id: id.to_owned(),
            session_id: self.peer.session_id.clone(),
            device_name: self.peer.device_name.clone(),
            name,
            direction: TransferDirection::Outgoing,
            total_bytes: total,
            completed_bytes: 0,
            state,
            error: None,
        })
    }

    fn state(&self, id: &str, state: TransferState, error: Option<String>) {
        self.tracker.set_state(
            &self.peer.session_id,
            id,
            TransferDirection::Outgoing,
            state,
            error,
        );
    }

    fn progress(&self, id: &str, count: u64) {
        self.tracker.progress(
            &self.peer.session_id,
            id,
            TransferDirection::Outgoing,
            count,
        );
    }

    fn written(&self, message: &BusinessMessage) {
        match message {
            BusinessMessage::File(
                FileMessage::Begin { transfer_id, .. }
                | FileMessage::ImageBegin { transfer_id, .. },
            ) => {
                self.state(transfer_id, TransferState::Transferring, None);
            }
            BusinessMessage::File(FileMessage::Chunk {
                transfer_id,
                offset,
                data,
            }) => {
                self.progress(transfer_id, offset.saturating_add(data.len() as u64));
            }
            BusinessMessage::File(FileMessage::End { transfer_id }) => {
                self.state(transfer_id, TransferState::Completed, None);
            }
            BusinessMessage::Clipboard(ClipboardMessage::Text { content_id, .. }) => {
                self.state(content_id, TransferState::Completed, None);
            }
            _ => {}
        }
    }
}

pub(super) struct Outgoing {
    pub peer: SessionPeer,
    urgent: mpsc::Sender<Frame>,
    uploads: mpsc::Sender<Upload>,
    previews: watch::Sender<Option<ClipboardMessage>>,
    cancellations: mpsc::Sender<String>,
    activity: Activity,
}

impl Outgoing {
    pub fn start(
        peer: SessionPeer,
        writer: SessionWriter,
        tracker: Arc<TransferTracker>,
    ) -> (Self, impl Future<Output = Result<(), String>>) {
        let (urgent, control) = mpsc::channel(128);
        let (uploads, jobs) = mpsc::channel(4);
        let (previews, latest) = watch::channel(None);
        let (cancellations, cancel) = mpsc::channel(64);
        let (bulk, frames) = mpsc::channel(1);
        let activity = Activity {
            tracker,
            peer: peer.clone(),
            cancelled: Arc::default(),
            offers: Arc::default(),
        };
        let producer = Producer {
            bulk,
            cancel,
            active: None,
            activity: activity.clone(),
        };
        let binary_file_chunks = peer.binary_file_chunks;
        let writer_activity = activity.clone();
        let drive_activity = activity.clone();
        let drive = async move {
            let result = tokio::select! {
                result = write_frames(writer, control, frames, binary_file_chunks, writer_activity) => result,
                result = producer.run(jobs, latest) => result,
            };
            if let Err(error) = &result {
                drive_activity.fail_pending(error);
            }
            result
        };
        (
            Self {
                peer,
                urgent,
                uploads,
                previews,
                cancellations,
                activity,
            },
            drive,
        )
    }

    fn enqueue(&self, frame: Frame) -> Result<(), String> {
        // Fail closed on overload. Blocking the reader could strand keys on
        // both machines if both sockets have a full write buffer.
        self.urgent
            .try_send(frame)
            .map_err(|_| "session control queue unavailable".into())
    }

    pub fn heartbeat(&self, kind: u8) -> Result<(), String> {
        self.enqueue(Frame::Heartbeat(kind))
    }

    pub fn send(&self, message: BusinessMessage) -> Result<(), String> {
        if !self.peer.supports_scroll
            && matches!(message, BusinessMessage::Input(InputMessage::Scroll { .. }))
        {
            return Ok(());
        }
        self.enqueue(Frame::Business(message))
    }

    pub fn clipboard(&self, message: ClipboardMessage) -> Result<(), String> {
        self.send(BusinessMessage::Clipboard(message))
    }

    pub fn command(&self, command: SessionCommand) -> Result<(), String> {
        match command {
            SessionCommand::ClipboardOffer { offer_id, kind } => {
                let message = match kind {
                    ClipboardOfferKind::Text { preview, length } => ClipboardMessage::TextOffer {
                        content_id: offer_id,
                        preview,
                        length,
                    },
                    ClipboardOfferKind::Image { mime_type, size } => ClipboardMessage::ImageOffer {
                        content_id: offer_id,
                        mime_type,
                        size,
                    },
                    ClipboardOfferKind::Files { files } => {
                        ClipboardMessage::FileOffer { offer_id, files }
                    }
                };
                self.previews.send_replace(Some(message));
                Ok(())
            }
            SessionCommand::RequestClipboardOffer {
                offer_id,
                paste_after,
            } => self.clipboard(ClipboardMessage::ContentRequest {
                content_id: offer_id,
                paste_after,
            }),
            SessionCommand::RequestFileOffer {
                offer_id,
                paste_after,
            } => self.clipboard(ClipboardMessage::FileRequest {
                offer_id,
                paste_after,
            }),
            SessionCommand::Input(input) => self.send(BusinessMessage::Input(input)),
            SessionCommand::CancelTransfer { .. } => Err("取消请求必须由会话处理".into()),
            SessionCommand::SendFile {
                path,
                total_bytes,
                accepted,
            } => {
                // The IPC caller may have gone away while the session's command
                // queue was busy. Do not start an unacknowledged upload then.
                if accepted.is_closed() {
                    return Ok(());
                }
                let result = match self.uploads.try_reserve() {
                    Ok(permit) => {
                        let id = uuid::Uuid::new_v4().to_string();
                        let name = path
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned();
                        match self
                            .activity
                            .start(&id, name, total_bytes, TransferState::Queued)
                        {
                            Ok(()) => {
                                permit.send(Upload::File {
                                    id,
                                    path,
                                    total_bytes,
                                });
                                Ok(())
                            }
                            Err(error) => Err(error),
                        }
                    }
                    Err(error) => Err(match error {
                        mpsc::error::TrySendError::Full(_) => {
                            "文件发送队列已满，请等待当前传输完成后重试".to_owned()
                        }
                        mpsc::error::TrySendError::Closed(_) => {
                            "连接已关闭，文件未发送，请重新连接后重试".to_owned()
                        }
                    }),
                };
                // Upload overload is a request failure. Keep heartbeats,
                // keyboard release and other session traffic running.
                let _ = accepted.send(result);
                Ok(())
            }
        }
    }

    pub fn reply(
        &self,
        offer_id: String,
        content: Option<Arc<LocalContent>>,
        paste_after: bool,
    ) -> Result<(), String> {
        let details = content.as_ref().map(|content| content_details(&content.0));
        let reason = if let Some(content) = content {
            if self
                .uploads
                .try_send(Upload::Reply {
                    offer_id: offer_id.clone(),
                    content,
                    paste_after,
                })
                .is_ok()
            {
                return Ok(());
            }
            "发送队列已满或连接已关闭，请稍后重试"
        } else {
            "剪贴板内容已失效，请在来源设备重新复制"
        };
        let (name, total) = details.unwrap_or_else(|| ("剪贴板内容".into(), 0));
        let id = uuid::Uuid::new_v4().to_string();
        if self
            .activity
            .start(&id, name, total, TransferState::Queued)
            .is_ok()
        {
            self.activity
                .state(&id, TransferState::Failed, Some(reason.into()));
        }
        self.send(BusinessMessage::File(FileMessage::Cancel {
            transfer_id: offer_id,
            reason: reason.into(),
        }))
    }

    pub fn cancel(&self, id: &str) {
        let id = self.activity.offer_for(id).unwrap_or_else(|| id.to_owned());
        if self.cancellations.try_send(id.clone()).is_err() {
            warn!(
                transfer_id = id,
                "cancellation queue full; dropping cancel hint"
            );
        }
    }

    pub fn notify_cancellation(
        &self,
        id: &str,
        direction: &TransferDirection,
        reason: &str,
    ) -> Result<(), String> {
        let offer = if *direction == TransferDirection::Outgoing {
            self.activity.offer_for(id).filter(|offer| offer != id)
        } else {
            None
        };
        // The offer cancels a request even if Begin has not reached the peer.
        // The transfer ID also removes a stream that has already started.
        // Reserve both slots before making local cancellation irreversible.
        let ids = offer.iter().map(String::as_str).chain(std::iter::once(id));
        let permits = self
            .urgent
            .try_reserve_many(1 + usize::from(offer.is_some()))
            .map_err(|_| "暂时无法发送取消通知，请稍后重试".to_owned())?;
        for (permit, id) in permits.zip(ids) {
            permit.send(Frame::Business(BusinessMessage::File(
                FileMessage::Cancel {
                    transfer_id: id.into(),
                    reason: reason.into(),
                },
            )));
        }
        Ok(())
    }

    pub fn cancel_local(&self, id: &str) {
        self.activity.cancel_local(id);
        self.cancel(id);
    }
}

// Report admission to the bounded upload queue, rather than admission to the
// session command queue. Keep this below the IPC client's five-second limit.
pub(super) async fn request_file_send(
    sessions: &SessionRegistry,
    session_id: &str,
    path: PathBuf,
    total_bytes: u64,
) -> Result<(), String> {
    let (accepted, result) = tokio::sync::oneshot::channel();
    tokio::time::timeout(Duration::from_secs(3), async {
        sessions
            .send(
                session_id,
                SessionCommand::SendFile {
                    path,
                    total_bytes,
                    accepted,
                },
            )
            .await?;
        result
            .await
            .map_err(|_| "连接已关闭，文件未进入发送队列".to_owned())?
    })
    .await
    .map_err(|_| "文件发送请求超时，请检查连接后重试".to_owned())?
}

pub(super) fn encode_business(
    message: &BusinessMessage,
    binary_file_chunks: bool,
    buffer: &mut Vec<u8>,
) -> Result<(Channel, u8), String> {
    buffer.clear();
    let channel = match message {
        BusinessMessage::Control(_) => Channel::Control,
        BusinessMessage::Clipboard(_) => Channel::Clipboard,
        BusinessMessage::Input(_) => Channel::Input,
        BusinessMessage::File(FileMessage::Chunk {
            transfer_id,
            offset,
            data,
        }) if binary_file_chunks => {
            encode_file_chunk(buffer, transfer_id, *offset, data)
                .map_err(|error| error.to_string())?;
            return Ok((Channel::File, BINARY_FILE_CHUNK));
        }
        BusinessMessage::File(_) => Channel::File,
    };
    serde_json::to_writer(buffer, message).map_err(|e| e.to_string())?;
    Ok((channel, 1))
}

async fn write_frames(
    mut writer: SessionWriter,
    mut control: mpsc::Receiver<Frame>,
    mut bulk: mpsc::Receiver<BusinessMessage>,
    binary_file_chunks: bool,
    activity: Activity,
) -> Result<(), String> {
    let mut buffer = Vec::with_capacity(CHUNK_SIZE + 256);
    loop {
        let next = tokio::select! {
            biased;
            Some(frame) = control.recv() => frame,
            Some(message) = bulk.recv() => Frame::Business(message),
            else => return Ok(()),
        };
        if let Frame::Business(message) = &next
            && activity.suppress(message)
        {
            continue;
        }
        buffer.clear();
        let (channel, kind) = match &next {
            Frame::Heartbeat(kind) => (Channel::Heartbeat, *kind),
            Frame::Business(message) => encode_business(message, binary_file_chunks, &mut buffer)?,
        };
        // Never interrupt a partial TLS frame to switch priorities. On write
        // timeout both halves are discarded, including pending input state.
        tokio::time::timeout(Duration::from_secs(15), writer.send(channel, kind, &buffer))
            .await
            .map_err(|_| "session write timed out".to_owned())?
            .map_err(|e| e.to_string())?;
        if let Frame::Business(message) = next {
            activity.written(&message);
        }
        if channel == Channel::File {
            tokio::task::yield_now().await;
        }
    }
}

struct Producer {
    bulk: mpsc::Sender<BusinessMessage>,
    cancel: mpsc::Receiver<String>,
    active: Option<String>,
    activity: Activity,
}

fn content_details(content: &ClipboardContent) -> (String, u64) {
    match content {
        ClipboardContent::Text(text) => ("文本".into(), text.len() as u64),
        ClipboardContent::Files(files) => (
            format!("{} 个文件", files.len()),
            files
                .iter()
                .fold(0u64, |size, file| size.saturating_add(file.size)),
        ),
        ClipboardContent::Image { data, .. } => ("图片".into(), data.len() as u64),
        ClipboardContent::ImageFile { size, .. } => ("图片".into(), *size),
    }
}

impl Producer {
    async fn run(
        mut self,
        mut jobs: mpsc::Receiver<Upload>,
        mut latest: watch::Receiver<Option<ClipboardMessage>>,
    ) -> Result<(), String> {
        loop {
            // Do not replace the preview on the receiving peer until the
            // whole batch has been queued. Only the latest copy is relevant.
            let job = tokio::select! {
                biased;
                Some(job) = jobs.recv() => job,
                Some(_) = self.cancel.recv() => continue,
                Ok(()) = latest.changed() => {
                    let preview = latest.borrow_and_update().clone();
                    if let Some(preview) = preview {
                        self.emit(BusinessMessage::Clipboard(preview)).await?;
                    }
                    continue;
                }
                else => return Ok(()),
            };
            let (job_id, name, total) = match &job {
                Upload::Reply {
                    offer_id, content, ..
                } => {
                    let (name, total) = content_details(&content.0);
                    (offer_id.clone(), name, total)
                }
                Upload::File {
                    id,
                    path,
                    total_bytes,
                } => (
                    id.clone(),
                    path.file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned(),
                    *total_bytes,
                ),
            };
            if let Err(error) = self.upload(job).await {
                warn!(%error, "file or clipboard upload cancelled");
                let failed_id = self.active.as_deref().unwrap_or(&job_id);
                let _ = self
                    .activity
                    .start(failed_id, name, total, TransferState::Queued);
                let state = if matches!(error.as_str(), CANCELLED_LOCALLY | CANCELLED_BY_PEER) {
                    TransferState::Cancelled
                } else {
                    TransferState::Failed
                };
                self.activity.state(failed_id, state, Some(error.clone()));
                // Before Begin or between files the offer ID cancels the
                // batch. After Begin use the active ID to remove its .part.
                {
                    let transfer_id = self.active.take().unwrap_or(job_id);
                    self.emit(BusinessMessage::File(FileMessage::Cancel {
                        transfer_id,
                        reason: error,
                    }))
                    .await?;
                }
            }
        }
    }

    async fn emit(&self, message: BusinessMessage) -> Result<(), String> {
        self.bulk
            .send(message)
            .await
            .map_err(|_| "session writer closed".into())
    }

    async fn upload(&mut self, job: Upload) -> Result<(), String> {
        let (offer_id, content, paste_after) = match job {
            Upload::Reply {
                offer_id,
                content,
                paste_after,
            } => (offer_id, content, paste_after),
            Upload::File {
                id,
                path,
                total_bytes,
            } => {
                return self
                    .file(&path, Some((id, total_bytes)), None, 0, 1, false)
                    .await;
            }
        };
        match &content.0 {
            ClipboardContent::Text(text) => {
                self.activity.start(
                    &offer_id,
                    "文本".into(),
                    text.len() as u64,
                    TransferState::Transferring,
                )?;
                let message = BusinessMessage::Clipboard(ClipboardMessage::Text {
                    content_id: offer_id.clone(),
                    text: text.clone(),
                    paste_after,
                });
                let encoded_len = serde_json::to_vec(&message)
                    .map(|bytes| bytes.len())
                    .unwrap_or(usize::MAX);
                if encoded_len > freesync_session::MAX_FRAME_PAYLOAD {
                    Err("文本内容超过 8 MiB 传输上限，请改为复制文本文件".into())
                } else {
                    self.emit(message).await
                }
            }
            ClipboardContent::Files(files) => {
                let count = u32::try_from(files.len()).map_err(|_| "too many files")?;
                for (index, file) in files.iter().enumerate() {
                    self.file(
                        &file.path,
                        None,
                        Some((&offer_id, file.size)),
                        index as u32,
                        count,
                        paste_after,
                    )
                    .await?;
                }
                Ok(())
            }
            ClipboardContent::Image { mime_type, data } => {
                self.image(
                    data.as_slice(),
                    &offer_id,
                    mime_type,
                    data.len() as u64,
                    paste_after,
                )
                .await
            }
            ClipboardContent::ImageFile {
                mime_type,
                path,
                size,
            } => {
                let (file, _) = open_file(path, Some(*size)).await?;
                self.image(file, &offer_id, mime_type, *size, paste_after)
                    .await
            }
        }
    }

    async fn image(
        &mut self,
        file: impl AsyncRead + Unpin,
        offer: &str,
        mime: &str,
        total_size: u64,
        paste_after: bool,
    ) -> Result<(), String> {
        validate_image_mime_type(mime)?;
        let id = uuid::Uuid::new_v4().to_string();
        self.activity
            .start(&id, "图片".into(), total_size, TransferState::Transferring)?;
        self.activity.link_offer(&id, offer);
        self.active = Some(id.clone());
        self.emit(BusinessMessage::File(FileMessage::ImageBegin {
            transfer_id: id.clone(),
            content_id: offer.into(),
            mime_type: mime.into(),
            total_size,
            paste_after,
        }))
        .await?;
        self.stream(file, id, Some(offer), total_size).await
    }

    async fn file(
        &mut self,
        path: &Path,
        queued: Option<(String, u64)>,
        offer: Option<(&str, u64)>,
        file_index: u32,
        file_count: u32,
        paste_after: bool,
    ) -> Result<(), String> {
        if let Some((id, _)) = &queued {
            self.check_cancelled(id, None)?;
        }
        if let Some((offer, _)) = offer {
            self.check_cancelled(offer, Some(offer))?;
        }
        let file_name = path
            .file_name()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "file path has no valid file name".to_owned())?;
        let (file, total_size) = open_file(
            path,
            queued
                .as_ref()
                .map(|(_, size)| *size)
                .or_else(|| offer.map(|(_, size)| size)),
        )
        .await?;
        let id = match queued {
            Some((id, _)) => {
                self.activity.state(&id, TransferState::Transferring, None);
                id
            }
            None => {
                let id = uuid::Uuid::new_v4().to_string();
                self.activity.start(
                    &id,
                    file_name.into(),
                    total_size,
                    TransferState::Transferring,
                )?;
                id
            }
        };
        self.active = Some(id.clone());
        let offer = offer.map(|(id, _)| id);
        if let Some(offer) = offer {
            self.activity.link_offer(&id, offer);
        }
        self.check_cancelled(&id, offer)?;
        self.emit(BusinessMessage::File(FileMessage::Begin {
            transfer_id: id.clone(),
            file_name: file_name.into(),
            total_size,
            offer_id: offer.map(str::to_owned),
            file_index,
            file_count,
            paste_after,
        }))
        .await?;
        self.stream(file, id, offer, total_size).await
    }

    async fn stream(
        &mut self,
        mut source: impl AsyncRead + Unpin,
        id: String,
        offer: Option<&str>,
        total: u64,
    ) -> Result<(), String> {
        self.active = Some(id.clone());
        let mut offset = 0;
        while offset < total {
            let count = (total - offset).min(CHUNK_SIZE as u64) as usize;
            let mut data = vec![0; count];
            // Never stream past the preview if the source grows. A short
            // read cancels this batch without poisoning the session.
            tokio::time::timeout(Duration::from_secs(15), source.read_exact(&mut data))
                .await
                .map_err(|_| "读取源文件超时，请检查文件是否仍可访问".to_owned())?
                .map_err(|e| format!("读取源文件失败（{e}）"))?;
            self.check_cancelled(&id, offer)?;
            self.emit(BusinessMessage::File(FileMessage::Chunk {
                transfer_id: id.clone(),
                offset,
                data,
            }))
            .await?;
            offset += count as u64;
        }
        self.check_cancelled(&id, offer)?;
        self.emit(BusinessMessage::File(FileMessage::End { transfer_id: id }))
            .await?;
        self.active = None;
        Ok(())
    }

    fn check_cancelled(&mut self, id: &str, offer: Option<&str>) -> Result<(), String> {
        if self.activity.is_cancelled(id)
            || offer.is_some_and(|offer| self.activity.is_cancelled(offer))
        {
            return Err(CANCELLED_LOCALLY.into());
        }
        while let Ok(cancelled) = self.cancel.try_recv() {
            if cancelled == id || Some(cancelled.as_str()) == offer {
                return Err(CANCELLED_BY_PEER.into());
            }
        }
        Ok(())
    }
}

async fn open_file(path: &Path, expected: Option<u64>) -> Result<(tokio::fs::File, u64), String> {
    tokio::time::timeout(Duration::from_secs(15), async {
        let file = tokio::fs::File::open(path)
            .await
            .map_err(|e| format!("打开源文件失败，请检查文件是否存在及读取权限：{e}"))?;
        let metadata = file
            .metadata()
            .await
            .map_err(|e| format!("读取源文件信息失败：{e}"))?;
        if !metadata.is_file() || expected.is_some_and(|size| metadata.len() != size) {
            return Err("源文件已改变，请重新复制或重新选择文件".into());
        }
        Ok((file, metadata.len()))
    })
    .await
    .map_err(|_| "打开源文件超时，请检查文件是否仍可访问".to_owned())?
}

#[cfg(test)]
mod tests {
    use super::super::clipboard_tests::{tls_pair, wait_for};
    use super::*;

    fn outgoing() -> (Outgoing, mpsc::Receiver<Upload>, mpsc::Receiver<Frame>) {
        let peer = SessionPeer {
            session_id: "session".into(),
            device_id: "peer".into(),
            device_name: "Peer".into(),
            public_key: [0; 32],
            binary_file_chunks: true,
            supports_scroll: true,
        };
        let (urgent, control) = mpsc::channel(128);
        let (uploads, jobs) = mpsc::channel(1);
        let (previews, _) = watch::channel(None);
        let (cancellations, _) = mpsc::channel(4);
        (
            Outgoing {
                peer: peer.clone(),
                urgent,
                uploads,
                previews,
                cancellations,
                activity: Activity {
                    tracker: Arc::default(),
                    peer,
                    cancelled: Arc::default(),
                    offers: Arc::default(),
                },
            },
            jobs,
            control,
        )
    }

    fn file_command() -> (
        SessionCommand,
        tokio::sync::oneshot::Receiver<Result<(), String>>,
    ) {
        let (accepted, result) = tokio::sync::oneshot::channel();
        (
            SessionCommand::SendFile {
                path: PathBuf::from("example.bin"),
                total_bytes: 42,
                accepted,
            },
            result,
        )
    }

    #[tokio::test]
    async fn file_admission_is_acknowledged_and_overload_keeps_control_usable() {
        let (outgoing, mut jobs, mut control) = outgoing();
        let (command, accepted) = file_command();
        outgoing.command(command).unwrap();
        assert_eq!(accepted.await.unwrap(), Ok(()));
        let queued = outgoing.activity.tracker.all();
        assert_eq!(queued.len(), 1);
        assert_eq!(queued[0].state, TransferState::Queued);
        assert_eq!(queued[0].completed_bytes, 0);
        let (command, accepted) = file_command();
        outgoing.command(command).unwrap();
        assert!(accepted.await.unwrap().unwrap_err().contains("队列已满"));
        outgoing.heartbeat(2).unwrap();
        assert!(matches!(control.recv().await, Some(Frame::Heartbeat(2))));
        assert!(matches!(
            jobs.recv().await,
            Some(Upload::File {
                total_bytes: 42,
                ..
            })
        ));
        assert!(jobs.try_recv().is_err());
        assert_eq!(outgoing.activity.tracker.all().len(), 1);
    }

    #[tokio::test]
    async fn closed_upload_queue_and_abandoned_requests_never_claim_acceptance() {
        let (outgoing, mut jobs, _) = outgoing();
        let (command, accepted) = file_command();
        drop(accepted);
        outgoing.command(command).unwrap();
        assert!(jobs.try_recv().is_err());
        assert!(outgoing.activity.tracker.all().is_empty());
        drop(jobs);
        let (command, accepted) = file_command();
        outgoing.command(command).unwrap();
        assert!(accepted.await.unwrap().unwrap_err().contains("连接已关闭"));
        assert!(outgoing.activity.tracker.all().is_empty());
    }

    #[tokio::test]
    async fn ipc_waits_for_upload_admission_after_the_session_receives_the_command() {
        let sessions = Arc::new(SessionRegistry::new());
        let (commands, mut received) = mpsc::channel(1);
        let _closed = sessions.register(
            SessionInfo {
                session_id: "session".into(),
                device_id: "peer".into(),
                device_name: "Peer".into(),
                state: "connected".into(),
            },
            commands,
        );
        let request = tokio::spawn(async move {
            request_file_send(&sessions, "session", PathBuf::from("example.bin"), 42).await
        });
        let command = received.recv().await.unwrap();
        assert!(!request.is_finished());
        let (outgoing, mut jobs, _) = outgoing();
        outgoing.command(command).unwrap();
        assert!(request.await.unwrap().is_ok());
        assert!(matches!(jobs.recv().await, Some(Upload::File { .. })));
    }

    #[tokio::test]
    async fn rejected_clipboard_upload_is_visible_and_reports_cancel_to_peer() {
        let (outgoing, _jobs, mut control) = outgoing();
        outgoing.reply("expired".into(), None, false).unwrap();
        let entries = outgoing.activity.tracker.all();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].state, TransferState::Failed);
        assert!(entries[0].error.as_ref().unwrap().contains("重新复制"));
        assert!(matches!(
            control.recv().await,
            Some(Frame::Business(BusinessMessage::File(FileMessage::Cancel { transfer_id, .. })))
                if transfer_id == "expired"
        ));
    }

    #[tokio::test]
    async fn oversized_text_records_failure_and_next_job_still_runs() {
        let (outgoing, jobs, _) = outgoing();
        let (bulk, mut frames) = mpsc::channel(1);
        let (_, cancel) = mpsc::channel(4);
        let (_, latest) = watch::channel(None);
        let producer = Producer {
            bulk,
            cancel,
            active: None,
            activity: outgoing.activity.clone(),
        };
        outgoing
            .reply(
                "oversized".into(),
                Some(Arc::new(LocalContent(ClipboardContent::Text(
                    "x".repeat(freesync_session::MAX_FRAME_PAYLOAD),
                )))),
                false,
            )
            .unwrap();
        let worker = tokio::spawn(producer.run(jobs, latest));
        assert!(matches!(
            frames.recv().await,
            Some(BusinessMessage::File(FileMessage::Cancel { transfer_id, .. }))
                if transfer_id == "oversized"
        ));
        assert_eq!(
            outgoing.activity.tracker.all()[0].state,
            TransferState::Failed
        );
        outgoing
            .reply(
                "retry".into(),
                Some(Arc::new(LocalContent(ClipboardContent::Text("ok".into())))),
                false,
            )
            .unwrap();
        assert!(matches!(
            frames.recv().await,
            Some(BusinessMessage::Clipboard(ClipboardMessage::Text { content_id, .. }))
                if content_id == "retry"
        ));
        worker.abort();
    }

    #[tokio::test]
    async fn local_cancel_skips_a_queued_upload_and_suppresses_already_buffered_frames() {
        let (outgoing, jobs, _) = outgoing();
        let (command, accepted) = file_command();
        outgoing.command(command).unwrap();
        accepted.await.unwrap().unwrap();
        let id = outgoing.activity.tracker.all()[0].transfer_id.clone();
        outgoing.cancel_local(&id);
        let chunk = BusinessMessage::File(FileMessage::Chunk {
            transfer_id: id.clone(),
            offset: 0,
            data: vec![1; 42],
        });
        assert!(outgoing.activity.suppress(&chunk));
        assert!(
            !outgoing
                .activity
                .suppress(&BusinessMessage::File(FileMessage::Cancel {
                    transfer_id: id.clone(),
                    reason: "cancel".into(),
                }))
        );
        let (bulk, mut frames) = mpsc::channel(1);
        let (_, cancel) = mpsc::channel(4);
        let (_, latest) = watch::channel(None);
        let producer = Producer {
            bulk,
            cancel,
            active: None,
            activity: outgoing.activity.clone(),
        };
        let worker = tokio::spawn(producer.run(jobs, latest));
        assert!(matches!(
            frames.recv().await,
            Some(BusinessMessage::File(FileMessage::Cancel { transfer_id, .. })) if transfer_id == id
        ));
        assert_eq!(
            outgoing.activity.tracker.all()[0].state,
            TransferState::Cancelled
        );
        assert_eq!(outgoing.activity.tracker.all()[0].completed_bytes, 0);
        worker.abort();
    }

    #[tokio::test]
    async fn scroll_is_sent_only_to_capable_peers_and_does_not_block_key_release() {
        let (mut outgoing, _jobs, mut control) = outgoing();
        let scroll = BusinessMessage::Input(InputMessage::Scroll {
            delta_x: 0,
            delta_y: 120,
            unit: freesync_protocol::ScrollUnit::Wheel,
        });
        outgoing.peer.supports_scroll = false;
        outgoing.send(scroll.clone()).unwrap();
        assert!(control.try_recv().is_err());
        outgoing
            .send(BusinessMessage::Input(InputMessage::Key {
                key: "Control".into(),
                pressed: false,
            }))
            .unwrap();
        assert!(matches!(
            control.recv().await,
            Some(Frame::Business(BusinessMessage::Input(InputMessage::Key {
                pressed: false,
                ..
            })))
        ));
        outgoing.peer.supports_scroll = true;
        outgoing.send(scroll.clone()).unwrap();
        assert!(
            matches!(control.recv().await, Some(Frame::Business(message)) if message == scroll)
        );
    }

    #[test]
    fn cancelling_one_outgoing_batch_member_also_suppresses_later_members() {
        let (outgoing, _jobs, _control) = outgoing();
        outgoing.activity.link_offer("first", "offer");
        outgoing.activity.link_offer("second", "offer");
        outgoing.cancel_local("first");
        assert!(outgoing.activity.is_cancelled("offer"));
        assert!(
            outgoing
                .activity
                .suppress(&BusinessMessage::File(FileMessage::Chunk {
                    transfer_id: "second".into(),
                    offset: 0,
                    data: vec![1],
                }))
        );
        assert!(
            !outgoing
                .activity
                .suppress(&BusinessMessage::File(FileMessage::Chunk {
                    transfer_id: "different-batch".into(),
                    offset: 0,
                    data: vec![1],
                }))
        );
    }

    #[tokio::test]
    async fn cancelling_before_begin_is_written_releases_the_offer_and_next_paste_over_tls() {
        cancellation_order_over_tls(false).await;
    }

    #[tokio::test]
    async fn cancelling_after_begin_is_written_cleans_the_part_and_next_paste_over_tls() {
        cancellation_order_over_tls(true).await;
    }

    async fn cancellation_order_over_tls(begin_written: bool) {
        let directory =
            std::env::temp_dir().join(format!("freesync-before-begin-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let (source, target, _, target_trust, address) = tls_pair(&directory).await;
        let (source_peer, mut source_reader, source_writer) = source.into_split();
        let session = source_peer.session_id.clone();
        let source_core = FreeSyncCore::new(PlatformServices::mock(), "Source".into()).unwrap();
        let target_core = Arc::new(
            FreeSyncCore::new(
                PlatformServices {
                    filesystem: Arc::new(freesync_platform::MockFilesystemAdapter::new(
                        directory.clone(),
                    )),
                    ..PlatformServices::mock()
                },
                "Target".into(),
            )
            .unwrap(),
        );
        let part = target_core
            .default_transfer_directory()
            .unwrap()
            .join(".freesync-not-yet-written.part");
        let target_sessions = Arc::new(SessionRegistry::new());
        let target_offers = Arc::new(FileOfferStore::new());
        target_offers.register_remote(
            "old-offer".into(),
            session.clone(),
            "Source".into(),
            vec![ClipboardFilePreview {
                name: "cancelled.bin".into(),
                size: 4,
            }],
        );
        let receiver = tokio::spawn(run_authenticated_session(
            target,
            address,
            target_core.clone(),
            target_trust,
            target_sessions.clone(),
            Arc::default(),
            target_offers.clone(),
        ));
        wait_for(|| !target_sessions.all().is_empty()).await;
        target_sessions
            .send(
                &session,
                SessionCommand::RequestFileOffer {
                    offer_id: "old-offer".into(),
                    paste_after: false,
                },
            )
            .await
            .unwrap();
        wait_for(|| {
            target_offers
                .requested_offer(&session, "old-offer", false)
                .is_some()
        })
        .await;
        let (outgoing, driver) =
            Outgoing::start(source_peer, source_writer, source_core.transfer_tracker());
        outgoing
            .activity
            .start(
                "not-yet-written",
                "cancelled.bin".into(),
                4,
                TransferState::Transferring,
            )
            .unwrap();
        outgoing.activity.link_offer("not-yet-written", "old-offer");
        outgoing
            .send(BusinessMessage::File(FileMessage::Begin {
                transfer_id: "not-yet-written".into(),
                file_name: "cancelled.bin".into(),
                total_size: 4,
                offer_id: Some("old-offer".into()),
                file_index: 0,
                file_count: 1,
                paste_after: false,
            }))
            .unwrap();
        let mut driver = Some(driver);
        let sender = if begin_written {
            let sender = tokio::spawn(driver.take().unwrap());
            wait_for(|| part.exists()).await;
            Some(sender)
        } else {
            // Leave the writer unpolled so the receiving daemon cannot
            // resolve this transfer ID to its clipboard offer yet.
            assert!(!part.exists());
            None
        };
        super::super::activity::cancel_transfer(
            &source_core,
            &outgoing,
            &mut HashMap::new(),
            &mut finalize::Batches::default(),
            &FileOfferStore::new(),
            "not-yet-written",
            TransferDirection::Outgoing,
        )
        .unwrap();
        let sender = sender.unwrap_or_else(|| tokio::spawn(driver.unwrap()));
        wait_for(|| target_offers.remote_clipboard_offers().is_empty() && !part.exists()).await;
        if begin_written {
            assert_eq!(
                target_core.transfer_tracker().all()[0].state,
                TransferState::Cancelled
            );
        } else {
            assert!(target_core.transfer_tracker().all().is_empty());
        }
        assert_eq!(
            source_core.transfer_tracker().all()[0].state,
            TransferState::Cancelled
        );
        outgoing
            .clipboard(ClipboardMessage::TextOffer {
                content_id: "next-offer".into(),
                preview: "retry".into(),
                length: 5,
            })
            .unwrap();
        wait_for(|| {
            target_offers
                .remote_clipboard_offers()
                .iter()
                .any(|offer| offer.offer_id == "next-offer")
        })
        .await;
        target_sessions
            .send(
                &session,
                SessionCommand::RequestClipboardOffer {
                    offer_id: "next-offer".into(),
                    paste_after: false,
                },
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let frame = source_reader.receive().await.unwrap();
                if frame.channel == Channel::Heartbeat {
                    if frame.message_type == 1 { outgoing.heartbeat(2).unwrap(); }
                    continue;
                }
                if matches!(decode_business(frame, outgoing.peer.binary_file_chunks).unwrap(),
                    BusinessMessage::Clipboard(ClipboardMessage::ContentRequest { content_id, .. }) if content_id == "next-offer"
                ) { break; }
            }
        }).await.unwrap();
        outgoing
            .clipboard(ClipboardMessage::Text {
                content_id: "next-offer".into(),
                text: "retry".into(),
                paste_after: false,
            })
            .unwrap();
        wait_for(|| {
            target_core.read_clipboard().unwrap() == Some(ClipboardContent::Text("retry".into()))
        })
        .await;
        assert!(target_offers.remote_clipboard_offers().is_empty());
        assert_eq!(target_sessions.all().len(), 1);
        sender.abort();
        receiver.abort();
        drop(source_reader);
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn paired_cancellation_notifications_are_admitted_together_or_rejected_together() {
        let (outgoing, _jobs, mut control) = outgoing();
        outgoing.activity.link_offer("transfer", "offer");
        for _ in 0..127 {
            outgoing.heartbeat(1).unwrap();
        }
        assert!(
            outgoing
                .notify_cancellation("transfer", &TransferDirection::Outgoing, "cancel")
                .is_err()
        );
        assert_eq!(control.len(), 127);
        assert!(!outgoing.activity.is_cancelled("transfer"));
        control.try_recv().unwrap();
        outgoing
            .notify_cancellation("transfer", &TransferDirection::Outgoing, "cancel")
            .unwrap();
        for _ in 0..126 {
            assert!(matches!(control.try_recv().unwrap(), Frame::Heartbeat(1)));
        }
        for expected in ["offer", "transfer"] {
            assert!(matches!(control.try_recv().unwrap(),
                Frame::Business(BusinessMessage::File(FileMessage::Cancel { transfer_id, .. })) if transfer_id == expected
            ));
        }
        assert!(control.try_recv().is_err());
    }
}
