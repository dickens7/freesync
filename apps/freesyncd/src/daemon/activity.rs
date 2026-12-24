use super::*;
use freesync_protocol::{TransferDirection, TransferInfo, TransferState};
use freesync_session::SessionPeer;

pub(super) async fn request_cancel(
    sessions: &SessionRegistry,
    session: &str,
    transfer_id: String,
    direction: TransferDirection,
) -> Result<(), String> {
    let (accepted, result) = tokio::sync::oneshot::channel();
    tokio::time::timeout(Duration::from_secs(3), async {
        sessions
            .send(
                session,
                SessionCommand::CancelTransfer {
                    transfer_id,
                    direction,
                    accepted,
                },
            )
            .await?;
        result
            .await
            .map_err(|_| "连接已关闭，无法确认取消结果".to_owned())?
    })
    .await
    .map_err(|_| "取消传输超时，请检查连接状态".to_owned())?
}

pub(super) fn cancel_transfer(
    core: &FreeSyncCore,
    outgoing: &outbound::Outgoing,
    incoming: &mut HashMap<String, IncomingFile>,
    batches: &mut finalize::Batches,
    offers: &FileOfferStore,
    id: &str,
    direction: TransferDirection,
) -> Result<(), String> {
    let session = &outgoing.peer.session_id;
    let tracker = core.transfer_tracker();
    let entry = tracker
        .all()
        .into_iter()
        .find(|item| {
            item.session_id == *session && item.transfer_id == id && item.direction == direction
        })
        .ok_or_else(|| "传输记录不存在或已过期".to_owned())?;
    if !matches!(
        entry.state,
        TransferState::Queued | TransferState::Transferring | TransferState::Preparing
    ) {
        return Err("传输已结束，无法再次取消".into());
    }
    let reason = "用户已取消传输";
    outgoing.notify_cancellation(id, &direction, reason)?;
    match direction {
        TransferDirection::Outgoing => outgoing.cancel_local(id),
        TransferDirection::Incoming => {
            cancel_incoming(core, &outgoing.peer, incoming, batches, id, reason);
            let offer = incoming
                .get(id)
                .and_then(IncomingFile::clipboard_offer_id)
                .or_else(|| batches.pending.get(id).map(String::as_str))
                .or_else(|| {
                    batches.staged.iter().find_map(|(offer, files)| {
                        files
                            .iter()
                            .any(|file| file.transfer_id == id)
                            .then_some(offer.as_str())
                    })
                })
                .map(str::to_owned);
            let cancelled_ids = incoming
                .values()
                .chain(batches.staged.values().flatten())
                .filter(|file| {
                    file.transfer_id == id
                        || offer
                            .as_deref()
                            .is_some_and(|offer| file.clipboard_offer_id() == Some(offer))
                })
                .map(|file| file.transfer_id.clone())
                .chain(std::iter::once(id.to_owned()))
                .collect::<Vec<_>>();
            for id in cancelled_ids {
                batches.remember_cancelled_transfer(&id);
            }
            if let Some(offer) = &offer {
                batches.remember_cancelled_offer(offer);
                offers.remove_remote_offer(offer, session);
                batches.staged.remove(offer);
            }
            incoming.retain(|_, file| {
                file.transfer_id != id
                    && offer
                        .as_deref()
                        .is_none_or(|offer| file.clipboard_offer_id() != Some(offer))
            });
        }
    }
    tracker.set_state(
        session,
        id,
        direction,
        TransferState::Cancelled,
        Some(reason.into()),
    );
    Ok(())
}

pub(super) fn file_message(
    core: &FreeSyncCore,
    peer: &SessionPeer,
    incoming: &mut HashMap<String, IncomingFile>,
    message: FileMessage,
) -> Result<Option<IncomingFile>, String> {
    let tracker = core.transfer_tracker();
    let (id, completed, cancelled) = match &message {
        FileMessage::Begin {
            transfer_id,
            file_name,
            total_size,
            ..
        }
        | FileMessage::ImageBegin {
            transfer_id,
            mime_type: file_name,
            total_size,
            ..
        } => {
            tracker.start(TransferInfo {
                transfer_id: transfer_id.clone(),
                session_id: peer.session_id.clone(),
                device_name: peer.device_name.clone(),
                name: file_name.clone(),
                direction: TransferDirection::Incoming,
                total_bytes: *total_size,
                completed_bytes: 0,
                state: TransferState::Transferring,
                error: None,
            })?;
            (transfer_id.clone(), None, None)
        }
        FileMessage::Chunk {
            transfer_id,
            offset,
            data,
        } => (
            transfer_id.clone(),
            Some(offset.saturating_add(data.len() as u64)),
            None,
        ),
        FileMessage::End { transfer_id } => (transfer_id.clone(), None, None),
        FileMessage::Cancel {
            transfer_id,
            reason,
        } => (transfer_id.clone(), None, Some(reason.clone())),
    };
    let result = super::handle_file_message(core, incoming, message);
    match &result {
        Err(error) => tracker.set_state(
            &peer.session_id,
            &id,
            TransferDirection::Incoming,
            TransferState::Failed,
            Some(error.clone()),
        ),
        Ok(Some(_)) => tracker.set_state(
            &peer.session_id,
            &id,
            TransferDirection::Incoming,
            TransferState::Preparing,
            None,
        ),
        Ok(None) => {
            if let Some(reason) = cancelled {
                tracker.set_state(
                    &peer.session_id,
                    &id,
                    TransferDirection::Incoming,
                    TransferState::Cancelled,
                    Some(reason),
                );
            } else if let Some(completed) = completed {
                tracker.progress(
                    &peer.session_id,
                    &id,
                    TransferDirection::Incoming,
                    completed,
                );
            }
        }
    }
    result
}

pub(super) fn cancel_incoming(
    core: &FreeSyncCore,
    peer: &SessionPeer,
    incoming: &HashMap<String, IncomingFile>,
    batches: &finalize::Batches,
    id: &str,
    reason: &str,
) {
    let offer = incoming
        .get(id)
        .and_then(IncomingFile::clipboard_offer_id)
        .or_else(|| batches.pending.get(id).map(String::as_str))
        .or_else(|| {
            batches.staged.iter().find_map(|(offer, files)| {
                files
                    .iter()
                    .any(|file| file.transfer_id == id)
                    .then_some(offer.as_str())
            })
        })
        .unwrap_or(id);
    let tracker = core.transfer_tracker();
    for file in incoming.values().chain(batches.staged.values().flatten()) {
        if file.transfer_id == id || file.clipboard_offer_id() == Some(offer) {
            tracker.set_state(
                &peer.session_id,
                &file.transfer_id,
                TransferDirection::Incoming,
                TransferState::Cancelled,
                Some(reason.into()),
            );
        }
    }
    for (transfer, current_offer) in &batches.pending {
        if transfer == id || current_offer == offer {
            tracker.set_state(
                &peer.session_id,
                transfer,
                TransferDirection::Incoming,
                TransferState::Cancelled,
                Some(reason.into()),
            );
        }
    }
}

pub(super) fn content_received(
    core: &FreeSyncCore,
    peer: &SessionPeer,
    id: &str,
    content: &ClipboardContent,
) -> Result<(), String> {
    let (name, size) = match content {
        ClipboardContent::Text(text) => ("文本".into(), text.len() as u64),
        ClipboardContent::Image { data, .. } => ("图片".into(), data.len() as u64),
        _ => return Err("剪贴板内容类型无效".into()),
    };
    core.transfer_tracker().start(TransferInfo {
        transfer_id: id.into(),
        session_id: peer.session_id.clone(),
        device_name: peer.device_name.clone(),
        name,
        direction: TransferDirection::Incoming,
        total_bytes: size,
        completed_bytes: size,
        state: TransferState::Preparing,
        error: None,
    })
}

pub(super) fn content_result(
    core: &FreeSyncCore,
    peer: &SessionPeer,
    id: &str,
    result: &Result<bool, String>,
) {
    let (state, error) = match result {
        Ok(true) => (TransferState::Ready, None),
        Ok(false) => (
            TransferState::Cancelled,
            Some("本机内容或粘贴目标已改变，已取消旧请求".into()),
        ),
        Err(error) => (TransferState::Failed, Some(error.clone())),
    };
    core.transfer_tracker().set_state(
        &peer.session_id,
        id,
        TransferDirection::Incoming,
        state,
        error,
    );
}
