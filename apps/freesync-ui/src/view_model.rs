use freesync_ipc::{
    ClipboardData, ClipboardOfferKind, LayoutDevice, ScreenLayout, SessionInfo, TransferState,
};

pub fn initial_window_size(usable_width: f32, usable_height: f32) -> (f32, f32) {
    // Leave room for native window decorations and a small margin around the
    // frame, including on displays whose usable area is smaller than our minimum.
    (
        1120_f32.min((usable_width - 32.).max(1.)),
        760_f32.min((usable_height - 64.).max(1.)),
    )
}

pub fn daemon_connection_error(error: &std::io::Error, start_daemon: bool) -> Option<String> {
    use std::io::ErrorKind;

    if !start_daemon
        && matches!(
            error.kind(),
            ErrorKind::NotFound | ErrorKind::ConnectionRefused
        )
    {
        return None;
    }
    let explanation = if start_daemon {
        "后台服务启动失败，请检查安装包与后台日志。"
    } else {
        match error.kind() {
            ErrorKind::PermissionDenied => "连接后台服务被拒绝，请检查本机权限。",
            ErrorKind::TimedOut | ErrorKind::WouldBlock => {
                "连接后台服务超时，请检查后台服务是否无响应。"
            }
            ErrorKind::InvalidData => {
                "后台服务信息无效或版本不兼容，请退出旧版后台并从完整安装包重新启动。"
            }
            _ => "无法连接后台服务，请检查后台日志。",
        }
    };
    Some(format!("{explanation}详情为 {error}"))
}

pub fn release_control_shortcut(is_macos: bool) -> &'static str {
    if is_macos {
        "Control + Option + Esc"
    } else {
        "Ctrl + Alt + Esc"
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    Overview,
    Devices,
    Layout,
    Clipboard,
    Settings,
}

impl Page {
    pub const ALL: [Self; 5] = [
        Self::Overview,
        Self::Devices,
        Self::Layout,
        Self::Clipboard,
        Self::Settings,
    ];
    pub fn title(self) -> &'static str {
        match self {
            Self::Overview => "概览",
            Self::Devices => "设备",
            Self::Layout => "屏幕布局",
            Self::Clipboard => "共享剪贴板",
            Self::Settings => "设置与诊断",
        }
    }
    pub fn description(self) -> &'static str {
        match self {
            Self::Overview => "连接你的设备，接着使用同一套键鼠和剪贴板",
            Self::Devices => "发现设备、核对比较码，并管理受信任的连接",
            Self::Layout => "安排两台设备的主屏方位，鼠标越过对应边缘即可切换",
            Self::Clipboard => "在源设备复制，在目标应用粘贴，内容按需到达",
            Self::Settings => "查看本机身份、连接信息与恢复步骤",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Side {
    Left,
    Right,
    Above,
    Below,
    Disabled,
}
impl Side {
    pub const ALL: [Self; 5] = [
        Self::Left,
        Self::Right,
        Self::Above,
        Self::Below,
        Self::Disabled,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Self::Left => "左侧",
            Self::Right => "右侧",
            Self::Above => "上方",
            Self::Below => "下方",
            Self::Disabled => "停用",
        }
    }
}

pub fn placed_layout(
    layout: &ScreenLayout,
    local_id: &str,
    target_id: &str,
    side: Side,
) -> Result<ScreenLayout, String> {
    if local_id == target_id {
        return Err("本机位置保持为布局原点".into());
    }
    let local = layout
        .devices
        .iter()
        .find(|d| d.device_id == local_id)
        .ok_or("未找到本机屏幕")?;
    let target = layout
        .devices
        .iter()
        .find(|d| d.device_id == target_id)
        .ok_or("未找到目标屏幕")?;
    let mut placed = target.clone();
    placed.enabled = side != Side::Disabled;
    let width = i32::try_from(target.width).map_err(|_| "屏幕宽度超出范围")?;
    let height = i32::try_from(target.height).map_err(|_| "屏幕高度超出范围")?;
    let local_width = i32::try_from(local.width).map_err(|_| "本机屏幕宽度超出范围")?;
    let local_height = i32::try_from(local.height).map_err(|_| "本机屏幕高度超出范围")?;
    let position = match side {
        Side::Left => Some((local.x.checked_sub(width), Some(local.y))),
        Side::Right => Some((local.x.checked_add(local_width), Some(local.y))),
        Side::Above => Some((Some(local.x), local.y.checked_sub(height))),
        Side::Below => Some((Some(local.x), local.y.checked_add(local_height))),
        Side::Disabled => None,
    };
    if let Some((x, y)) = position {
        placed.x = x.ok_or("屏幕坐标超出范围")?;
        placed.y = y.ok_or("屏幕坐标超出范围")?;
    }
    let mut next = layout.clone();
    for device in &mut next.devices {
        if device.device_id == target_id {
            *device = placed.clone();
        } else if device.device_id != local_id && placed.enabled && overlaps(device, &placed) {
            device.enabled = false;
        }
    }
    Ok(next)
}
fn overlaps(a: &LayoutDevice, b: &LayoutDevice) -> bool {
    i64::from(a.x) < i64::from(b.x) + i64::from(b.width)
        && i64::from(b.x) < i64::from(a.x) + i64::from(a.width)
        && i64::from(a.y) < i64::from(b.y) + i64::from(b.height)
        && i64::from(b.y) < i64::from(a.y) + i64::from(a.height)
}

pub fn selected_session<'a>(
    sessions: &'a [SessionInfo],
    selected_id: Option<&str>,
) -> Option<&'a SessionInfo> {
    selected_id.and_then(|id| sessions.iter().find(|s| s.session_id == id))
}

pub fn format_bytes(size: u64) -> String {
    if size >= 1024 * 1024 * 1024 {
        format!("{:.2} GiB", size as f64 / (1024. * 1024. * 1024.))
    } else if size >= 1024 * 1024 {
        format!("{:.2} MiB", size as f64 / (1024. * 1024.))
    } else if size >= 1024 {
        format!("{:.1} KiB", size as f64 / 1024.)
    } else {
        format!("{size} B")
    }
}

fn text_preview(text: &str) -> String {
    let mut characters = text.chars();
    let mut preview = characters.by_ref().take(240).collect::<String>();
    if characters.next().is_some() {
        preview.push('…');
    }
    preview.replace('\r', "").replace('\n', " ↵ ")
}

pub fn active_transfer(state: &TransferState) -> bool {
    matches!(
        state,
        TransferState::Queued | TransferState::Transferring | TransferState::Preparing
    )
}

pub fn offer_summary(kind: &ClipboardOfferKind) -> (&'static str, String) {
    match kind {
        ClipboardOfferKind::Text { preview, length } => {
            ("文本", format!("{length} 字符\n{}", text_preview(preview)))
        }
        ClipboardOfferKind::Image { mime_type, size } => {
            ("图片", format!("{mime_type} · {}", format_bytes(*size)))
        }
        ClipboardOfferKind::Files { files } => {
            let bytes = files
                .iter()
                .fold(0u64, |total, file| total.saturating_add(file.size));
            let mut names = files
                .iter()
                .take(5)
                .map(|f| f.name.as_str())
                .collect::<Vec<_>>()
                .join("、");
            if files.len() > 5 {
                names.push_str(" …");
            }
            (
                "文件",
                format!("{} 个文件 · {}\n{names}", files.len(), format_bytes(bytes)),
            )
        }
    }
}

pub fn local_clipboard_summary(content: Option<&ClipboardData>) -> (&'static str, String) {
    match content {
        Some(ClipboardData::Text(text)) if !text.is_empty() => ("文本", text_preview(text)),
        Some(ClipboardData::Image { mime_type, data }) => (
            "图片",
            format!("{mime_type} · {}", format_bytes(data.len() as u64)),
        ),
        Some(ClipboardData::ImageReference { mime_type, size }) => {
            ("图片", format!("{mime_type} · {}", format_bytes(*size)))
        }
        Some(ClipboardData::Files { files }) => offer_summary(&ClipboardOfferKind::Files {
            files: files.clone(),
        }),
        _ => (
            "暂无内容",
            "复制文本、图片或文件后，在另一台设备的目标应用中粘贴".into(),
        ),
    }
}

pub fn device_state(trusted: bool, connected: bool) -> &'static str {
    match (trusted, connected) {
        (_, true) => "已连接",
        (true, false) => "已信任 · 未连接",
        (false, false) => "待配对",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normal_offline_connection_does_not_repeat_the_offline_card() {
        for kind in [
            std::io::ErrorKind::NotFound,
            std::io::ErrorKind::ConnectionRefused,
        ] {
            let error = std::io::Error::new(kind, "connection detail");
            assert!(daemon_connection_error(&error, false).is_none());
            let startup = daemon_connection_error(&error, true).unwrap();
            assert!(startup.contains("后台服务启动失败"));
            assert!(startup.contains("connection detail"));
        }
    }

    #[test]
    fn genuine_connection_errors_keep_diagnostic_details() {
        for kind in [
            std::io::ErrorKind::PermissionDenied,
            std::io::ErrorKind::InvalidData,
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::WouldBlock,
            std::io::ErrorKind::Other,
        ] {
            let error = std::io::Error::new(kind, "connection detail");
            assert!(
                daemon_connection_error(&error, false)
                    .unwrap()
                    .contains("connection detail")
            );
        }
    }

    #[test]
    fn release_shortcut_uses_platform_key_names() {
        assert_eq!(release_control_shortcut(true), "Control + Option + Esc");
        assert_eq!(release_control_shortcut(false), "Ctrl + Alt + Esc");
    }

    #[test]
    fn initial_window_fits_the_usable_display() {
        assert_eq!(initial_window_size(1512., 859.), (1120., 760.));
        assert_eq!(initial_window_size(1024., 768.), (992., 704.));
        assert_eq!(initial_window_size(980., 680.), (948., 616.));
        assert_eq!(initial_window_size(20., 40.), (1., 1.));
    }
    fn screen(id: &str, x: i32, y: i32) -> LayoutDevice {
        LayoutDevice {
            device_id: id.into(),
            x,
            y,
            width: 1920,
            height: 1080,
            enabled: true,
        }
    }
    fn layout() -> ScreenLayout {
        ScreenLayout {
            devices: vec![
                screen("local", 0, 0),
                screen("peer", 1920, 0),
                screen("old", -1920, 0),
            ],
        }
    }
    #[test]
    fn four_directions_align_rectangles() {
        for (side, expected) in [
            (Side::Left, (-1920, 0)),
            (Side::Right, (1920, 0)),
            (Side::Above, (0, -1080)),
            (Side::Below, (0, 1080)),
        ] {
            let result = placed_layout(&layout(), "local", "peer", side).unwrap();
            assert_eq!((result.devices[1].x, result.devices[1].y), expected);
            assert!(result.devices[1].enabled);
        }
    }
    #[test]
    fn moving_to_occupied_side_disables_previous_peer() {
        let result = placed_layout(&layout(), "local", "peer", Side::Left).unwrap();
        assert!(!result.devices[2].enabled);
        assert!(result.devices[0].enabled);
    }
    #[test]
    fn disabling_preserves_position() {
        let result = placed_layout(&layout(), "local", "peer", Side::Disabled).unwrap();
        assert_eq!(result.devices[1].x, 1920);
        assert!(!result.devices[1].enabled);
        assert!(result.devices[2].enabled);
    }
    #[test]
    fn bad_layout_does_not_mutate_original() {
        let original = layout();
        assert!(placed_layout(&original, "local", "local", Side::Right).is_err());
        assert!(placed_layout(&original, "local", "missing", Side::Right).is_err());
        assert_eq!(original, layout());
    }
    #[test]
    fn no_implicit_recipient_or_fallback() {
        let sessions = vec![SessionInfo {
            session_id: "first".into(),
            device_id: "device".into(),
            device_name: "Laptop".into(),
            state: "connected".into(),
        }];
        assert!(selected_session(&sessions, None).is_none());
        assert!(selected_session(&sessions, Some("expired")).is_none());
        assert_eq!(
            selected_session(&sessions, Some("first"))
                .unwrap()
                .device_name,
            "Laptop"
        );
    }
    #[test]
    fn discoverable_does_not_mean_connected() {
        assert_eq!(device_state(false, false), "待配对");
        assert_eq!(device_state(true, false), "已信任 · 未连接");
        assert_eq!(device_state(true, true), "已连接");
    }
    #[test]
    fn byte_summary_handles_extremes() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert!(format_bytes(u64::MAX).ends_with("GiB"));
    }
    #[test]
    fn placement_rejects_coordinate_overflow() {
        let mut original = layout();
        original.devices[0].x = i32::MAX;
        assert!(placed_layout(&original, "local", "peer", Side::Right).is_err());
        original.devices[0].x = i32::MIN;
        assert!(placed_layout(&original, "local", "peer", Side::Left).is_err());
    }

    #[test]
    fn text_previews_are_bounded_and_keep_unicode() {
        let text = "中\n".repeat(300);
        let (_, summary) = local_clipboard_summary(Some(&ClipboardData::Text(text.clone())));
        assert!(summary.ends_with('…'));
        assert!(!summary.contains('\n'));
        assert!(summary.contains("中 ↵ "));
        let (_, remote) = offer_summary(&ClipboardOfferKind::Text {
            preview: text,
            length: 600,
        });
        assert!(remote.ends_with('…'));
        assert!(remote.chars().count() < 600);
    }

    #[test]
    fn only_active_transfers_can_be_cancelled() {
        for state in [
            TransferState::Queued,
            TransferState::Transferring,
            TransferState::Preparing,
        ] {
            assert!(active_transfer(&state));
        }
        for state in [
            TransferState::Ready,
            TransferState::Completed,
            TransferState::Cancelled,
            TransferState::Failed,
        ] {
            assert!(!active_transfer(&state));
        }
    }

    #[test]
    fn file_preview_total_does_not_overflow() {
        let files = vec![
            freesync_ipc::ClipboardFilePreview {
                name: "first".into(),
                size: u64::MAX,
            },
            freesync_ipc::ClipboardFilePreview {
                name: "second".into(),
                size: 1,
            },
        ];
        let (_, text) = offer_summary(&ClipboardOfferKind::Files { files });
        assert!(text.contains("2 个文件"));
    }
}
