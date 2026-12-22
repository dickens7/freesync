//! A single v5 writer, with one bounded bulk producer per session. The reader
//! never awaits a write, even when both peers are pasting large files.
use super::*;
use freesync_session::{
    BINARY_FILE_CHUNK, FILE_CHUNK_BYTES as CHUNK_SIZE, SessionPeer, SessionWriter,
    encode_file_chunk,
};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::sync::watch;

enum Frame {
    Heartbeat(u8),
    Business(BusinessMessage),
}

enum Upload {
    File(PathBuf),
    Reply {
        offer_id: String,
        content: Arc<LocalContent>,
        paste_after: bool,
    },
}

pub(super) struct Outgoing {
    pub peer: SessionPeer,
    urgent: mpsc::Sender<Frame>,
    uploads: mpsc::Sender<Upload>,
    previews: watch::Sender<Option<ClipboardMessage>>,
    cancellations: mpsc::Sender<String>,
}

impl Outgoing {
    pub fn start(
        peer: SessionPeer,
        writer: SessionWriter,
    ) -> (Self, impl Future<Output = Result<(), String>>) {
        let (urgent, control) = mpsc::channel(128);
        let (uploads, jobs) = mpsc::channel(4);
        let (previews, latest) = watch::channel(None);
        let (cancellations, cancel) = mpsc::channel(64);
        let (bulk, frames) = mpsc::channel(1);
        let producer = Producer {
            bulk,
            cancel,
            active: None,
        };
        let binary_file_chunks = peer.binary_file_chunks;
        let drive = async move {
            tokio::select! {
                result = write_frames(writer, control, frames, binary_file_chunks) => result,
                result = producer.run(jobs, latest) => result,
            }
        };
        (
            Self {
                peer,
                urgent,
                uploads,
                previews,
                cancellations,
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
            SessionCommand::SendFile(path) => {
                if self.uploads.try_send(Upload::File(path)).is_err() {
                    warn!("file upload queue is busy; skipping SendFile without closing session");
                }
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
            "upload already in progress"
        } else {
            "clipboard offer expired"
        };
        self.send(BusinessMessage::File(FileMessage::Cancel {
            transfer_id: offer_id,
            reason: reason.into(),
        }))
    }

    pub fn cancel(&self, id: &str) {
        if self.cancellations.try_send(id.to_owned()).is_err() {
            warn!(
                transfer_id = id,
                "cancellation queue full; dropping cancel hint"
            );
        }
    }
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
) -> Result<(), String> {
    let mut buffer = Vec::with_capacity(CHUNK_SIZE + 256);
    loop {
        let next = tokio::select! {
            biased;
            Some(frame) = control.recv() => frame,
            Some(message) = bulk.recv() => Frame::Business(message),
            else => return Ok(()),
        };
        buffer.clear();
        let (channel, kind) = match next {
            Frame::Heartbeat(kind) => (Channel::Heartbeat, kind),
            Frame::Business(message) => encode_business(&message, binary_file_chunks, &mut buffer)?,
        };
        // Never interrupt a partial TLS frame to switch priorities. On write
        // timeout both halves are discarded, including pending input state.
        tokio::time::timeout(Duration::from_secs(15), writer.send(channel, kind, &buffer))
            .await
            .map_err(|_| "session write timed out".to_owned())?
            .map_err(|e| e.to_string())?;
        if channel == Channel::File {
            tokio::task::yield_now().await;
        }
    }
}

struct Producer {
    bulk: mpsc::Sender<BusinessMessage>,
    cancel: mpsc::Receiver<String>,
    active: Option<String>,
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
            let offer_id = match &job {
                Upload::Reply { offer_id, .. } => Some(offer_id.clone()),
                Upload::File(_) => None,
            };
            if let Err(error) = self.upload(job).await {
                warn!(%error, "file or clipboard upload cancelled");
                // Before Begin or between files the offer ID cancels the
                // batch. After Begin use the active ID to remove its .part.
                if let Some(transfer_id) = self.active.take().or(offer_id) {
                    self.emit(BusinessMessage::File(FileMessage::Cancel {
                        transfer_id,
                        reason: "clipboard transfer cancelled".into(),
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
            Upload::File(path) => return self.file(&path, None, 0, 1, false).await,
        };
        match &content.0 {
            ClipboardContent::Text(text) => {
                let message = BusinessMessage::Clipboard(ClipboardMessage::Text {
                    content_id: offer_id.clone(),
                    text: text.clone(),
                    paste_after,
                });
                let encoded_len = serde_json::to_vec(&message)
                    .map(|bytes| bytes.len())
                    .unwrap_or(usize::MAX);
                if encoded_len > freesync_session::MAX_FRAME_PAYLOAD {
                    self.emit(BusinessMessage::File(FileMessage::Cancel {
                        transfer_id: offer_id,
                        reason: "clipboard text exceeds 8 MiB frame limit".into(),
                    }))
                    .await
                } else {
                    self.emit(message).await
                }
            }
            ClipboardContent::Files(files) => {
                let count = u32::try_from(files.len()).map_err(|_| "too many files")?;
                for (index, file) in files.iter().enumerate() {
                    self.file(
                        &file.path,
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
        offer: Option<(&str, u64)>,
        file_index: u32,
        file_count: u32,
        paste_after: bool,
    ) -> Result<(), String> {
        let file_name = path
            .file_name()
            .and_then(|value| value.to_str())
            .filter(|value| !value.is_empty())
            .ok_or_else(|| "file path has no valid file name".to_owned())?;
        let (file, total_size) = open_file(path, offer.map(|(_, size)| size)).await?;
        let id = uuid::Uuid::new_v4().to_string();
        let offer = offer.map(|(id, _)| id);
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
            source
                .read_exact(&mut data)
                .await
                .map_err(|e| format!("read file failed: {e}"))?;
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
        while let Ok(cancelled) = self.cancel.try_recv() {
            if cancelled == id || Some(cancelled.as_str()) == offer {
                return Err("cancelled by peer".into());
            }
        }
        Ok(())
    }
}

async fn open_file(path: &Path, expected: Option<u64>) -> Result<(tokio::fs::File, u64), String> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| format!("open file failed: {e}"))?;
    let metadata = file
        .metadata()
        .await
        .map_err(|e| format!("read metadata failed: {e}"))?;
    if !metadata.is_file() || expected.is_some_and(|size| metadata.len() != size) {
        return Err("clipboard file changed before paste".into());
    }
    Ok((file, metadata.len()))
}
