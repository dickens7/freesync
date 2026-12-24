use std::collections::VecDeque;
use std::sync::Mutex;

use freesync_protocol::{TransferDirection, TransferInfo, TransferState};

const HISTORY_LIMIT: usize = 128;

/// Bounded in-memory activity shared by the daemon, workers and UI snapshots.
/// Active transfers are retained. New work is rejected when every slot is busy.
pub struct TransferTracker {
    entries: Mutex<VecDeque<TransferInfo>>,
    capacity: usize,
}

impl Default for TransferTracker {
    fn default() -> Self {
        Self {
            entries: Mutex::new(VecDeque::new()),
            capacity: HISTORY_LIMIT,
        }
    }
}

fn terminal(state: &TransferState) -> bool {
    matches!(
        state,
        TransferState::Ready
            | TransferState::Completed
            | TransferState::Cancelled
            | TransferState::Failed
    )
}

fn shorten(value: &mut String, max: usize) {
    if value.len() > max {
        let mut end = max;
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        value.truncate(end);
    }
}

impl TransferTracker {
    pub fn start(&self, mut info: TransferInfo) -> Result<(), String> {
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        if entries.iter().any(|item| {
            item.session_id == info.session_id
                && item.transfer_id == info.transfer_id
                && item.direction == info.direction
        }) {
            return Err("传输标识已存在".to_owned());
        }
        if entries.len() >= self.capacity {
            let Some(index) = entries.iter().position(|item| terminal(&item.state)) else {
                return Err("正在处理的传输过多，请稍后重试".to_owned());
            };
            entries.remove(index);
        }
        shorten(&mut info.name, 512);
        shorten(&mut info.device_name, 128);
        if let Some(error) = &mut info.error {
            shorten(error, 1024);
        }
        info.completed_bytes = info.completed_bytes.min(info.total_bytes);
        entries.push_back(info);
        Ok(())
    }

    pub fn all(&self) -> Vec<TransferInfo> {
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .rev()
            .cloned()
            .collect()
    }

    pub fn progress(&self, session: &str, id: &str, direction: TransferDirection, completed: u64) {
        self.change(session, id, direction, |item| {
            item.completed_bytes = item.completed_bytes.max(completed.min(item.total_bytes));
            item.state = TransferState::Transferring;
        });
    }

    pub fn set_state(
        &self,
        session: &str,
        id: &str,
        direction: TransferDirection,
        state: TransferState,
        mut error: Option<String>,
    ) {
        if let Some(error) = &mut error {
            shorten(error, 1024);
        }
        self.change(session, id, direction, |item| {
            if matches!(state, TransferState::Ready | TransferState::Completed) {
                item.completed_bytes = item.total_bytes;
            }
            item.state = state;
            item.error = error;
        });
    }

    fn change(
        &self,
        session: &str,
        id: &str,
        direction: TransferDirection,
        change: impl FnOnce(&mut TransferInfo),
    ) {
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(item) = entries.iter_mut().find(|item| {
            item.session_id == session && item.transfer_id == id && item.direction == direction
        }) && !terminal(&item.state)
        {
            change(item);
        }
    }

    pub fn close_session(&self, session: &str, reason: &str) {
        let mut entries = self.entries.lock().unwrap_or_else(|p| p.into_inner());
        for item in entries
            .iter_mut()
            .filter(|item| item.session_id == session && !terminal(&item.state))
        {
            item.state = TransferState::Cancelled;
            let mut error = reason.to_owned();
            shorten(&mut error, 1024);
            item.error = Some(error);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(session: &str, id: &str) -> TransferInfo {
        TransferInfo {
            transfer_id: id.into(),
            session_id: session.into(),
            device_name: "Peer".into(),
            name: "file.txt".into(),
            direction: TransferDirection::Incoming,
            total_bytes: 10,
            completed_bytes: 0,
            state: TransferState::Queued,
            error: None,
        }
    }

    #[test]
    fn history_is_bounded_and_active_work_is_not_evicted() {
        let tracker = TransferTracker {
            capacity: 2,
            ..Default::default()
        };
        tracker.start(item("s", "active")).unwrap();
        tracker.start(item("s", "done")).unwrap();
        assert!(tracker.start(item("s", "blocked")).is_err());
        tracker.set_state(
            "s",
            "done",
            TransferDirection::Incoming,
            TransferState::Completed,
            None,
        );
        tracker.start(item("s", "next")).unwrap();
        let entries = tracker.all();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].transfer_id, "next");
        assert_eq!(entries[1].transfer_id, "active");
    }

    #[test]
    fn progress_and_terminal_states_are_monotonic_and_session_bound() {
        let tracker = TransferTracker::default();
        tracker.start(item("a", "same")).unwrap();
        tracker.start(item("b", "same")).unwrap();
        tracker.progress("a", "same", TransferDirection::Incoming, 8);
        tracker.progress("a", "same", TransferDirection::Incoming, 2);
        assert_eq!(tracker.all()[1].completed_bytes, 8);
        tracker.set_state(
            "a",
            "same",
            TransferDirection::Incoming,
            TransferState::Failed,
            Some("disk full".into()),
        );
        tracker.set_state(
            "a",
            "same",
            TransferDirection::Incoming,
            TransferState::Completed,
            None,
        );
        tracker.close_session("b", "连接已关闭");
        let entries = tracker.all();
        assert_eq!(entries[0].state, TransferState::Cancelled);
        assert_eq!(entries[1].state, TransferState::Failed);
        assert_eq!(entries[1].error.as_deref(), Some("disk full"));
    }
}
