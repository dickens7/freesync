use std::{net::IpAddr, path::PathBuf};

use freesync_ipc::{
    ClipboardData, ClipboardOfferInfo, ClipboardOfferKind, DiscoveredDevice, FileOfferInfo,
    IpcClient, LayoutDevice, PendingPairing, ScreenLayout, SessionInfo,
};
use gpui_kit::{
    AppContext, Context, Entity, Hsla, IntoElement, ParentElement, Render, Styled, TaskExt, Window,
    WindowOptions, application,
    base::StyledExt,
    component::{
        ActiveTheme, Icon, IconName, Sizable, Theme, ThemeMode,
        alert::Alert,
        button::{Button, ButtonVariants},
        input::{Input, InputState},
        label::Label,
        scroll::ScrollableElement as _,
        sidebar::{
            Sidebar, SidebarFooter, SidebarGroup, SidebarHeader, SidebarMenu, SidebarMenuItem,
        },
        tag::Tag,
    },
    div,
    gpui::{ObjectFit, StyledImage, img},
    prelude::FluentBuilder as _,
    px, size,
};

const DEFAULT_PAIRING_PORT: u16 = 24800;
const DEFAULT_SESSION_PORT: u16 = 24801;

fn freesync_logo_path() -> PathBuf {
    if let Ok(executable) = std::env::current_exe()
        && let Some(contents_dir) = executable.parent().and_then(|path| path.parent())
    {
        let sibling = executable.with_file_name("FreeSync.png");
        if sibling.is_file() {
            return sibling;
        }
        let bundled = contents_dir.join("Resources/FreeSync.png");
        if bundled.is_file() {
            return bundled;
        }
    }

    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../assets/freesync-icon-concept.png")
}

fn format_bytes(size: u64) -> String {
    if size >= 1024 * 1024 * 1024 {
        format!("{:.2} GiB", size as f64 / (1024. * 1024. * 1024.))
    } else if size >= 1024 * 1024 {
        format!("{:.2} MiB", size as f64 / (1024. * 1024.))
    } else if size >= 1024 {
        format!("{:.1} KiB", size as f64 / 1024.)
    } else {
        format!("{} B", size)
    }
}

pub fn run() {
    let snapshot = UiSnapshot::placeholder();
    let window_options = WindowOptions {
        titlebar: Some(gpui_kit::TitlebarOptions {
            title: Some("FreeSync".into()),
            ..Default::default()
        }),
        window_min_size: Some(size(px(980.), px(680.))),
        ..WindowOptions::default()
    };

    application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);

            gpui_kit::open_window(window_options, cx, |window, cx| {
                let view = cx.new(|cx| FreeSyncWindow::new(snapshot, window, cx));
                view.update(cx, |view, cx| {
                    view.refresh_async(cx, None);
                    FreeSyncWindow::watch_daemon(cx);
                });
                view
            })
            .detach_and_log_err(cx);
        });
}

struct UiSnapshot {
    daemon_online: bool,
    daemon_status: String,
    device_name: String,
    device_id: String,
    devices: Vec<DiscoveredDevice>,
    pending_pairings: Vec<PendingPairing>,
    sessions: Vec<SessionInfo>,
    clipboard: Option<ClipboardData>,
    clipboard_offers: Vec<ClipboardOfferInfo>,
    transfer_directory: String,
    file_offers: Vec<FileOfferInfo>,
    layout: ScreenLayout,
    error: Option<String>,
}

#[derive(Clone, Copy)]
struct UiColors {
    background: Hsla,
    panel: Hsla,
    border: Hsla,
    foreground: Hsla,
    muted: Hsla,
    primary: Hsla,
    success: Hsla,
    warning: Hsla,
    danger: Hsla,
}

impl UiColors {
    fn from_theme(theme: &Theme) -> Self {
        Self {
            background: theme.background,
            panel: theme.popover,
            border: theme.border,
            foreground: theme.foreground,
            muted: theme.muted_foreground,
            primary: theme.primary,
            success: theme.success,
            warning: theme.warning,
            danger: theme.danger,
        }
    }
}

impl UiSnapshot {
    fn placeholder() -> Self {
        Self {
            daemon_online: false,
            daemon_status: "正在连接后台服务…".to_owned(),
            device_name: "本机".to_owned(),
            device_id: "local".to_owned(),
            devices: Vec::new(),
            pending_pairings: Vec::new(),
            sessions: Vec::new(),
            clipboard: None,
            clipboard_offers: Vec::new(),
            transfer_directory: "正在读取…".to_owned(),
            file_offers: Vec::new(),
            layout: ScreenLayout::default(),
            error: None,
        }
    }

    fn load() -> Self {
        match IpcClient::connect("freesync-ui") {
            Ok(mut client) => {
                let mut errors = Vec::new();
                let (daemon_online, daemon_status, device_name, device_id) =
                    match client.get_status_info() {
                        Ok((state, device_name, device_id)) => (
                            true,
                            format!("后台服务在线 · {state}"),
                            device_name,
                            device_id,
                        ),
                        Err(error) => {
                            errors.push(error.to_string());
                            (
                                false,
                                "后台服务不可用".to_owned(),
                                "本机".to_owned(),
                                "local".to_owned(),
                            )
                        }
                    };
                let devices = match client.list_devices() {
                    Ok(devices) => devices,
                    Err(error) => {
                        errors.push(error.to_string());
                        Vec::new()
                    }
                };
                let pending_pairings = match client.list_pending_pairings() {
                    Ok(pairings) => pairings,
                    Err(error) => {
                        errors.push(error.to_string());
                        Vec::new()
                    }
                };
                let sessions = match client.list_sessions() {
                    Ok(sessions) => sessions,
                    Err(error) => {
                        errors.push(error.to_string());
                        Vec::new()
                    }
                };
                let clipboard = match client.read_clipboard() {
                    Ok(content) => content,
                    Err(error) => {
                        errors.push(error.to_string());
                        None
                    }
                };
                let transfer_directory = match client.transfer_directory() {
                    Ok(path) => path,
                    Err(error) => {
                        errors.push(error.to_string());
                        "不可用".to_owned()
                    }
                };
                let clipboard_offers = match client.list_clipboard_offers() {
                    Ok(offers) => offers,
                    Err(error) => {
                        errors.push(error.to_string());
                        Vec::new()
                    }
                };
                let layout = match client.get_layout() {
                    Ok(layout) => layout,
                    Err(error) => {
                        errors.push(error.to_string());
                        ScreenLayout::default()
                    }
                };
                let file_offers = match client.list_file_offers() {
                    Ok(offers) => offers,
                    Err(error) => {
                        errors.push(error.to_string());
                        Vec::new()
                    }
                };
                Self {
                    daemon_online,
                    daemon_status,
                    device_name,
                    device_id,
                    devices,
                    pending_pairings,
                    sessions,
                    clipboard,
                    clipboard_offers,
                    transfer_directory,
                    file_offers,
                    layout,
                    error: (!errors.is_empty()).then(|| errors.join(" · ")),
                }
            }
            Err(error) => Self {
                daemon_online: false,
                daemon_status: format!("后台服务不可用 · {error}"),
                device_name: "本机".to_owned(),
                device_id: "local".to_owned(),
                devices: Vec::new(),
                pending_pairings: Vec::new(),
                sessions: Vec::new(),
                clipboard: None,
                clipboard_offers: Vec::new(),
                transfer_directory: "不可用".to_owned(),
                file_offers: Vec::new(),
                layout: ScreenLayout::default(),
                error: Some(error.to_string()),
            },
        }
    }
}

struct FreeSyncWindow {
    logo_path: PathBuf,
    daemon_online: bool,
    daemon_status: String,
    device_name: String,
    device_id: String,
    devices: Vec<DiscoveredDevice>,
    pending_pairings: Vec<PendingPairing>,
    sessions: Vec<SessionInfo>,
    clipboard: Option<ClipboardData>,
    clipboard_offers: Vec<ClipboardOfferInfo>,
    transfer_directory: String,
    file_offers: Vec<FileOfferInfo>,
    layout: ScreenLayout,
    notice: String,
    error: Option<String>,
    loading: bool,
    confirm_revoke: Option<String>,
    active_nav: String,
    manual_ip: Entity<InputState>,
    manual_pairing_port: Entity<InputState>,
    manual_session_port: Entity<InputState>,
    file_path: Entity<InputState>,
    file_preview_path: String,
    file_preview_state: Option<Result<(String, u64), String>>,
}

impl FreeSyncWindow {
    fn new(snapshot: UiSnapshot, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let manual_ip = cx.new(|cx| InputState::new(window, cx).placeholder("目标设备 IP"));
        let manual_pairing_port = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("配对端口")
                .default_value(DEFAULT_PAIRING_PORT.to_string())
        });
        let manual_session_port = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("会话端口")
                .default_value(DEFAULT_SESSION_PORT.to_string())
        });
        let file_path = cx.new(|cx| InputState::new(window, cx).placeholder("选择或输入文件路径"));
        Self {
            logo_path: freesync_logo_path(),
            daemon_online: snapshot.daemon_online,
            daemon_status: snapshot.daemon_status,
            device_name: snapshot.device_name,
            device_id: snapshot.device_id,
            devices: snapshot.devices,
            pending_pairings: snapshot.pending_pairings,
            sessions: snapshot.sessions,
            clipboard: snapshot.clipboard,
            clipboard_offers: snapshot.clipboard_offers,
            transfer_directory: snapshot.transfer_directory,
            file_offers: snapshot.file_offers,
            layout: snapshot.layout,
            notice: "准备就绪".to_owned(),
            error: snapshot.error,
            loading: false,
            confirm_revoke: None,
            active_nav: "屏幕布局".to_owned(),
            manual_ip,
            manual_pairing_port,
            manual_session_port,
            file_path,
            file_preview_path: String::new(),
            file_preview_state: None,
        }
    }

    fn sync_file_preview(&mut self, trimmed_path: &str, cx: &mut Context<Self>) {
        if self.file_preview_path == trimmed_path {
            return;
        }
        self.file_preview_path = trimmed_path.to_owned();
        if trimmed_path.is_empty() {
            self.file_preview_state = None;
            return;
        }
        let target_path = trimmed_path.to_owned();
        self.file_preview_state = Some(Err("正在检查文件…".to_owned()));
        let probe_path = target_path.clone();
        let task = cx.background_spawn(async move {
            let path = std::path::Path::new(&probe_path);
            match std::fs::metadata(path) {
                Ok(metadata) if metadata.is_file() => Ok((
                    path.file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("未命名文件")
                        .to_owned(),
                    metadata.len(),
                )),
                Ok(_) => Err("路径不是普通文件".to_owned()),
                Err(_) => Err("文件尚未找到".to_owned()),
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                if view.file_preview_path == target_path {
                    view.file_preview_state = Some(result);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn apply_snapshot(&mut self, snapshot: UiSnapshot) {
        self.daemon_online = snapshot.daemon_online;
        self.daemon_status = snapshot.daemon_status;
        self.device_name = snapshot.device_name;
        self.device_id = snapshot.device_id;
        self.devices = snapshot.devices;
        self.pending_pairings = snapshot.pending_pairings;
        self.sessions = snapshot.sessions;
        self.clipboard = snapshot.clipboard;
        self.clipboard_offers = snapshot.clipboard_offers;
        self.transfer_directory = snapshot.transfer_directory;
        self.file_offers = snapshot.file_offers;
        self.layout = snapshot.layout;
        self.error = snapshot.error;
        self.loading = false;
    }

    // Poll only metadata over a reusable authenticated connection. An idle
    // window must not cause a system clipboard read or a new image snapshot.
    fn watch_daemon(cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            let mut client = None;
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(850))
                    .await;
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        let mut ipc = match client.take() {
                            Some(connected) => connected,
                            None => IpcClient::connect("freesync-ui-watch")?,
                        };
                        let data = (
                            ipc.list_pending_pairings()?,
                            ipc.list_sessions()?,
                            ipc.list_clipboard_offers()?,
                            ipc.list_file_offers()?,
                            ipc.list_devices()?,
                            ipc.get_layout()?,
                        );
                        Ok::<_, std::io::Error>((ipc, data))
                    })
                    .await;
                let updates = match result {
                    Ok((ipc, data)) => {
                        client = Some(ipc);
                        Some(data)
                    }
                    Err(_) => {
                        client = None;
                        None
                    }
                };
                if this
                    .update(cx, |view, cx| {
                        if view.loading {
                            return;
                        }
                        if view.daemon_online != updates.is_some() {
                            view.refresh_async(cx, None);
                            return;
                        }
                        let Some((pending, sessions, offers, files, devices, layout)) = updates
                        else {
                            return;
                        };
                        if view.pending_pairings != pending
                            || view.sessions != sessions
                            || view.clipboard_offers != offers
                            || view.file_offers != files
                            || view.devices != devices
                            || view.layout != layout
                        {
                            view.pending_pairings = pending;
                            view.sessions = sessions;
                            view.clipboard_offers = offers;
                            view.file_offers = files;
                            view.devices = devices;
                            view.layout = layout;
                            cx.notify();
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn refresh_async(&mut self, cx: &mut Context<Self>, success_notice: Option<String>) {
        if self.loading {
            return;
        }
        self.confirm_revoke = None;
        self.loading = true;
        let task = cx.background_spawn(async { UiSnapshot::load() });
        cx.spawn(async move |this, cx| {
            let snapshot = task.await;
            let _ = this.update(cx, |view, cx| {
                view.apply_snapshot(snapshot);
                if let Some(notice) = success_notice {
                    view.notice = notice;
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn add_manual_device(
        &mut self,
        address: String,
        pairing_port: String,
        session_port: String,
        cx: &mut Context<Self>,
    ) {
        let address = address.trim().to_owned();
        if address.is_empty() {
            self.notice = "请输入目标设备 IP".to_owned();
            return;
        }
        if address.parse::<IpAddr>().is_err() {
            self.notice = "IP 地址格式不正确".to_owned();
            return;
        }
        let pairing_port = match pairing_port.trim().parse::<u16>() {
            Ok(port) if port > 0 => port,
            _ => {
                self.notice = "配对端口格式不正确".to_owned();
                return;
            }
        };
        let session_port = match session_port.trim().parse::<u16>() {
            Ok(port) if port > 0 => port,
            _ => {
                self.notice = "会话端口格式不正确".to_owned();
                return;
            }
        };
        if self.loading {
            return;
        }
        self.confirm_revoke = None;
        self.loading = true;
        self.error = None;
        self.notice = format!("正在连接 {address}…");
        let task = cx.background_spawn(async move {
            IpcClient::connect("freesync-ui").and_then(|mut client| {
                client.add_manual_device(&address, pairing_port, session_port)
            })
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.loading = false;
                view.notice = match result {
                    Ok(device) => format!("已添加 {}，请核对设备指纹后配对", device.device_name),
                    Err(error) => format!("添加设备失败 · {error}"),
                };
                view.refresh_async(cx, None);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_pairing(&mut self, device_id: String, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.confirm_revoke = None;
        self.loading = true;
        self.error = None;
        self.notice = "正在发起配对…".to_owned();
        let task = cx.background_spawn(async move {
            IpcClient::connect("freesync-ui")
                .and_then(|mut client| client.start_pairing(&device_id))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.loading = false;
                view.notice = match result {
                    Ok(()) => {
                        "配对请求已发起，请先在下方“待确认配对”确认比较码，再在对端批准".to_owned()
                    }
                    Err(error) => format!("发起配对失败 · {error}"),
                };
                view.refresh_async(cx, None);
                cx.notify();
            });
        })
        .detach();
    }

    fn connect_device(&mut self, device_id: String, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.confirm_revoke = None;
        self.loading = true;
        self.error = None;
        self.notice = "正在建立认证会话…".to_owned();
        let task = cx.background_spawn(async move {
            IpcClient::connect("freesync-ui")
                .and_then(|mut client| client.connect_device(&device_id))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.loading = false;
                view.notice = match result {
                    Ok(()) => "已发起会话连接，正在等待对端响应".to_owned(),
                    Err(error) => format!("建立会话失败 · {error}"),
                };
                view.refresh_async(cx, None);
                cx.notify();
            });
        })
        .detach();
    }

    fn decide_pairing(&mut self, session_id: String, accepted: bool, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.confirm_revoke = None;
        self.loading = true;
        self.error = None;
        self.notice = if accepted {
            "正在批准配对…".to_owned()
        } else {
            "正在拒绝配对…".to_owned()
        };
        let task = cx.background_spawn(async move {
            IpcClient::connect("freesync-ui")
                .and_then(|mut client| client.decide_pairing(&session_id, accepted))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.loading = false;
                view.notice = match result {
                    Ok(()) if accepted => "已批准配对请求".to_owned(),
                    Ok(()) => "已拒绝配对请求".to_owned(),
                    Err(error) => format!("处理配对请求失败 · {error}"),
                };
                view.refresh_async(cx, None);
                cx.notify();
            });
        })
        .detach();
    }

    fn revoke_device(&mut self, device_id: String, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.error = None;
        self.notice = "正在撤销设备信任…".to_owned();
        let task = cx.background_spawn(async move {
            IpcClient::connect("freesync-ui")
                .and_then(|mut client| client.revoke_device(&device_id))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.loading = false;
                view.notice = match result {
                    Ok(()) => "已撤销设备信任".to_owned(),
                    Err(error) => format!("撤销设备信任失败 · {error}"),
                };
                view.refresh_async(cx, None);
                cx.notify();
            });
        })
        .detach();
    }

    fn request_revoke_device(&mut self, device_id: String, cx: &mut Context<Self>) {
        if self.confirm_revoke.as_deref() == Some(device_id.as_str()) {
            self.confirm_revoke = None;
            self.revoke_device(device_id, cx);
        } else {
            self.confirm_revoke = Some(device_id);
            self.notice = "再次点击确认撤销信任".to_owned();
            cx.notify();
        }
    }

    fn clear_clipboard(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.notice = "正在清空本机剪贴板…".to_owned();
        let task = cx.background_spawn(async {
            IpcClient::connect("freesync-ui").and_then(|mut client| client.clear_clipboard())
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.loading = false;
                view.notice = match result {
                    Ok(()) => "本机剪贴板已清空".to_owned(),
                    Err(error) => format!("清空剪贴板失败 · {error}"),
                };
                view.refresh_async(cx, None);
                cx.notify();
            });
        })
        .detach();
    }

    fn send_file(&mut self, path: String, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        let path = path.trim().to_owned();
        if path.is_empty() {
            self.notice = "请输入要发送的文件路径".to_owned();
            return;
        }
        let Some(session_id) = self
            .sessions
            .first()
            .map(|session| session.session_id.clone())
        else {
            self.notice = "请先建立认证会话，再发送文件".to_owned();
            return;
        };
        self.loading = true;
        self.notice = "正在准备文件传输…".to_owned();
        let task = cx.background_spawn(async move {
            IpcClient::connect("freesync-ui")
                .and_then(|mut client| client.send_file(&session_id, &path))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.loading = false;
                view.notice = match result {
                    Ok(()) => "文件已开始流式传输".to_owned(),
                    Err(error) => format!("文件传输启动失败 · {error}"),
                };
                view.refresh_async(cx, None);
                cx.notify();
            });
        })
        .detach();
    }

    fn paste_file_offer(&mut self, offer: FileOfferInfo, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.notice = format!("正在按需准备 {} 个文件…", offer.files.len());
        let task = cx.background_spawn(async move {
            IpcClient::connect("freesync-ui")
                .and_then(|mut client| client.paste_file_offer(&offer.session_id, &offer.offer_id))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.loading = false;
                view.notice = match result {
                    Ok(()) => "已请求远端文件，传输完成后将自动写入剪贴板".to_owned(),
                    Err(error) => format!("按需准备文件失败 · {error}"),
                };
                view.refresh_async(cx, None);
                cx.notify();
            });
        })
        .detach();
    }

    fn paste_clipboard_offer(&mut self, offer: ClipboardOfferInfo, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.notice = match &offer.kind {
            ClipboardOfferKind::Text { .. } => "正在按需准备文本…".to_owned(),
            ClipboardOfferKind::Image { .. } => "正在按需准备图片…".to_owned(),
            ClipboardOfferKind::Files { files } => {
                format!("正在按需准备 {} 个文件…", files.len())
            }
        };
        let task = cx.background_spawn(async move {
            IpcClient::connect("freesync-ui").and_then(|mut client| {
                client.paste_clipboard_offer(&offer.session_id, &offer.offer_id)
            })
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.loading = false;
                view.notice = match result {
                    Ok(()) => "已请求远端内容，传输完成后将自动写入剪贴板".to_owned(),
                    Err(error) => format!("按需准备剪贴板内容失败 · {error}"),
                };
                view.refresh_async(cx, None);
                cx.notify();
            });
        })
        .detach();
    }

    fn effective_layout(&self) -> ScreenLayout {
        let mut layout = self.layout.clone();
        if layout.devices.is_empty() {
            layout.devices.push(LayoutDevice {
                device_id: self.device_id.clone(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                enabled: true,
            });
        }
        for session in &self.sessions {
            if !layout
                .devices
                .iter()
                .any(|d| d.device_id == session.device_id)
            {
                layout.devices.push(LayoutDevice {
                    device_id: session.device_id.clone(),
                    x: 1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    enabled: false,
                });
            }
        }
        layout
    }

    fn move_layout_device(&mut self, device_id: String, side: i32, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        let mut next_layout = self.effective_layout();
        let Some(local) = next_layout
            .devices
            .iter()
            .find(|device| device.device_id == self.device_id)
            .cloned()
        else {
            return;
        };
        if device_id == self.device_id {
            return;
        }
        let Some(target) = next_layout
            .devices
            .iter()
            .find(|device| device.device_id == device_id)
        else {
            return;
        };
        let x = if side < 0 {
            local.x.saturating_sub(target.width as i32)
        } else {
            local.x.saturating_add(local.width as i32)
        };
        for device in &mut next_layout.devices {
            if device.device_id == device_id {
                device.enabled = side != 0;
                if device.enabled {
                    device.x = x;
                    device.y = local.y;
                }
            } else if side != 0 && device.x == x && device.device_id != self.device_id {
                device.enabled = false;
            }
        }
        self.loading = true;
        self.notice = "正在保存屏幕布局…".to_owned();
        let task = cx.background_spawn(async move {
            IpcClient::connect("freesync-ui")
                .and_then(|mut client| client.set_layout(next_layout.clone()))
                .map(|_| next_layout)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.loading = false;
                view.notice = match result {
                    Ok(layout) => {
                        view.layout = layout;
                        "屏幕布局已保存".to_owned()
                    }
                    Err(error) => format!("保存屏幕布局失败 · {error}"),
                };
                cx.notify();
            });
        })
        .detach();
    }
}

fn stat_card(
    icon_name: IconName,
    label: &'static str,
    value: String,
    detail: &'static str,
    accent: Hsla,
    colors: &UiColors,
) -> impl IntoElement {
    div()
        .flex_1()
        .min_w(px(180.))
        .min_h(px(112.))
        .p_4()
        .v_flex()
        .gap_2()
        .rounded(px(12.))
        .bg(colors.panel)
        .border_1()
        .border_color(colors.border)
        .shadow_sm()
        .child(
            div()
                .h_flex()
                .items_center()
                .justify_between()
                .child(Icon::new(icon_name).size_4().text_color(accent))
                .child(Label::new(detail).text_color(colors.muted).text_xs()),
        )
        .child(
            Label::new(value)
                .text_lg()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD),
        )
        .child(Label::new(label).text_color(colors.muted).text_xs())
}

fn device_card(
    name: String,
    subtitle: &'static str,
    address: String,
    local: bool,
    trusted: bool,
    actions: Vec<Button>,
    colors: &UiColors,
) -> impl IntoElement {
    let status = if local {
        Tag::success().small().child("本机")
    } else if trusted {
        Tag::success().small().child("已信任")
    } else {
        Tag::warning().small().child("待配对")
    };
    let icon_name = if local {
        IconName::Cpu
    } else {
        IconName::Network
    };
    let icon_background = if local || trusted {
        colors.success
    } else {
        colors.primary
    };

    let mut card = div()
        .w(px(232.))
        .min_h(px(156.))
        .p_4()
        .v_flex()
        .gap_3()
        .rounded(px(12.))
        .bg(colors.panel)
        .border_1()
        .border_color(if trusted || local {
            colors.success
        } else {
            colors.border
        })
        .shadow_sm()
        .child(
            div()
                .h_flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .size(px(36.))
                        .rounded(px(10.))
                        .bg(icon_background)
                        .items_center()
                        .justify_center()
                        .child(Icon::new(icon_name).size_5().text_color(colors.foreground)),
                )
                .child(status),
        )
        .child(
            Label::new(name)
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .text_color(colors.foreground),
        )
        .child(Label::new(subtitle).text_color(colors.muted).text_xs())
        .child(Label::new(address).text_color(colors.muted).text_xs());
    if !actions.is_empty() {
        card = card.child(div().h_flex().items_center().gap_2().children(actions));
    }
    card
}

impl Render for FreeSyncWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let devices = self.devices.clone();
        let pending_pairings = self.pending_pairings.clone();
        let sessions = self.sessions.clone();
        let clipboard = self.clipboard.clone();
        let transfer_directory = self.transfer_directory.clone();
        let file_offers = self.file_offers.clone();
        let clipboard_offers = self.clipboard_offers.clone();
        let layout = self.effective_layout();
        let manual_ip = self.manual_ip.clone();
        let manual_pairing_port = self.manual_pairing_port.clone();
        let manual_session_port = self.manual_session_port.clone();
        let file_path = self.file_path.clone();
        let theme = cx.theme();
        let colors = UiColors::from_theme(theme);
        let background = colors.background;
        let panel_background = colors.panel;
        let border = colors.border;
        let foreground = colors.foreground;
        let muted = colors.muted;
        let primary = colors.primary;
        let success = colors.success;
        let warning = colors.warning;
        let danger = colors.danger;

        let trusted_count = devices.iter().filter(|device| device.trusted).count();
        let pending_count = pending_pairings.len();
        let session_count = sessions.len();
        let file_path_value = file_path.read(cx).value().to_string();
        self.sync_file_preview(file_path_value.trim(), cx);
        let file_preview = self.file_preview_state.clone();

        let mut file_offer_list = div().v_flex().gap_2();
        if file_offers.is_empty() {
            file_offer_list = file_offer_list.child(
                Label::new("没有待粘贴的远程文件")
                    .text_color(muted)
                    .text_xs(),
            );
        } else {
            for offer in file_offers.iter().cloned() {
                let offer_for_action = offer.clone();
                let summary = offer
                    .files
                    .iter()
                    .map(|file| file.name.as_str())
                    .collect::<Vec<_>>()
                    .join("、");
                file_offer_list = file_offer_list.child(
                    div()
                        .h_flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .p_3()
                        .rounded(px(10.))
                        .bg(background)
                        .border_1()
                        .border_color(border)
                        .child(
                            div()
                                .v_flex()
                                .gap_0()
                                .child(
                                    Label::new(format!("{} · {}", offer.device_name, summary))
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD),
                                )
                                .child(
                                    Label::new(format!("{} 个文件 · 按需传输", offer.files.len()))
                                        .text_color(muted)
                                        .text_xs(),
                                ),
                        )
                        .child(
                            Button::new(format!(
                                "paste-file-offer-{}-{}",
                                offer.session_id, offer.offer_id
                            ))
                            .primary()
                            .small()
                            .label("准备粘贴")
                            .loading(self.loading)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.paste_file_offer(offer_for_action.clone(), cx);
                                    cx.notify();
                                },
                            )),
                        ),
                );
            }
        }

        let mut clipboard_offer_list = div().v_flex().gap_2();
        if clipboard_offers.is_empty() {
            clipboard_offer_list = clipboard_offer_list.child(
                Label::new("没有待粘贴的远端内容")
                    .text_color(muted)
                    .text_xs(),
            );
        } else {
            for offer in clipboard_offers.iter().cloned() {
                let offer_for_action = offer.clone();
                let (title, detail) = match &offer.kind {
                    ClipboardOfferKind::Text { preview, length } => (
                        format!("{} · 文本", offer.device_name),
                        format!("{} 字符 · {}", length, preview.replace('\n', " ↵ ")),
                    ),
                    ClipboardOfferKind::Image { mime_type, size } => (
                        format!("{} · 图片", offer.device_name),
                        format!("{} · {}", mime_type, format_bytes(*size)),
                    ),
                    ClipboardOfferKind::Files { files } => (
                        format!("{} · 文件", offer.device_name),
                        format!(
                            "{} 个文件 · {}",
                            files.len(),
                            format_bytes(files.iter().map(|file| file.size).sum())
                        ),
                    ),
                };
                clipboard_offer_list = clipboard_offer_list.child(
                    div()
                        .h_flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .p_3()
                        .rounded(px(10.))
                        .bg(background)
                        .border_1()
                        .border_color(border)
                        .child(
                            div()
                                .v_flex()
                                .gap_0()
                                .child(
                                    Label::new(title).font_weight(gpui_kit::FontWeight::SEMIBOLD),
                                )
                                .child(Label::new(detail).text_color(muted).text_xs()),
                        )
                        .child(
                            Button::new(format!(
                                "paste-clipboard-offer-{}-{}",
                                offer.session_id, offer.offer_id
                            ))
                            .primary()
                            .small()
                            .label("准备粘贴")
                            .loading(self.loading)
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.paste_clipboard_offer(offer_for_action.clone(), cx);
                                    cx.notify();
                                },
                            )),
                        ),
                );
            }
        }

        let active_nav = self.active_nav.clone();
        let sidebar = Sidebar::new("app-sidebar")
            .collapsible(false)
            .w(px(244.))
            .header(
                SidebarHeader::new().child(
                    div()
                        .h_flex()
                        .items_center()
                        .gap_3()
                        .child(
                            div()
                                .size(px(34.))
                                .rounded(px(10.))
                                .overflow_hidden()
                                .items_center()
                                .justify_center()
                                .child(
                                    img(self.logo_path.clone())
                                        .size(px(34.))
                                        .object_fit(ObjectFit::Contain),
                                ),
                        )
                        .child(
                            div()
                                .v_flex()
                                .gap_0()
                                .child(
                                    Label::new("FreeSync")
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD),
                                )
                                .child(Label::new("设备协同").text_color(muted).text_xs()),
                        ),
                ),
            )
            .child(
                SidebarGroup::new("工作区").child(
                    SidebarMenu::new().children([
                        SidebarMenuItem::new("屏幕布局")
                            .id("nav-layout")
                            .icon(IconName::LayoutDashboard)
                            .active(active_nav == "屏幕布局")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_nav = "屏幕布局".to_owned();
                                cx.notify();
                            })),
                        SidebarMenuItem::new("设备")
                            .id("nav-devices")
                            .icon(IconName::Network)
                            .active(active_nav == "设备")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_nav = "设备".to_owned();
                                cx.notify();
                            })),
                        SidebarMenuItem::new("剪贴板")
                            .id("nav-clipboard")
                            .icon(IconName::Copy)
                            .active(active_nav == "剪贴板")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_nav = "剪贴板".to_owned();
                                cx.notify();
                            })),
                        SidebarMenuItem::new("文件传输")
                            .id("nav-files")
                            .icon(IconName::Folder)
                            .active(active_nav == "文件")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_nav = "文件".to_owned();
                                cx.notify();
                            })),
                    ]),
                ),
            )
            .child(
                SidebarGroup::new("应用").child(
                    SidebarMenu::new().child(
                        SidebarMenuItem::new("设置")
                            .id("nav-settings")
                            .icon(IconName::Settings)
                            .active(active_nav == "设置")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.active_nav = "设置".to_owned();
                                this.notice = "运行状态已同步".to_owned();
                                cx.notify();
                            })),
                    ),
                ),
            )
            .footer(
                SidebarFooter::new().child(
                    div()
                        .h_flex()
                        .items_center()
                        .gap_2()
                        .child(div().size(px(8.)).rounded_full().bg(if self.daemon_online {
                            success
                        } else {
                            warning
                        }))
                        .child(
                            div()
                                .v_flex()
                                .gap_0()
                                .child(
                                    Label::new(if self.daemon_online {
                                        "后台服务在线"
                                    } else {
                                        "后台服务离线"
                                    })
                                    .text_xs(),
                                )
                                .child(Label::new(self.notice.clone()).text_color(muted).text_xs()),
                        ),
                ),
            );

        let mut topology = div()
            .h_flex()
            .items_center()
            .justify_center()
            .gap_4()
            .flex_wrap();
        topology = topology.child(device_card(
            self.device_name.clone(),
            "当前控制端 · 键盘、鼠标、剪贴板",
            "本机服务".to_owned(),
            true,
            true,
            Vec::new(),
            &colors,
        ));
        if devices.is_empty() {
            topology = topology
                .child(Icon::new(IconName::ArrowRight).size_5().text_color(muted))
                .child(
                    div()
                        .w(px(232.))
                        .min_h(px(156.))
                        .p_4()
                        .v_flex()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .rounded(px(12.))
                        .border_1()
                        .border_color(border)
                        .child(Icon::new(IconName::Plus).size_5().text_color(primary))
                        .child(Label::new("添加另一台设备").text_color(muted))
                        .child(Label::new("从下方输入 IP 地址").text_color(muted).text_xs()),
                );
        } else {
            for device in devices.iter().cloned() {
                let device_id = device.device_id.clone();
                let connected = sessions
                    .iter()
                    .any(|session| session.device_id == device.device_id);
                let actions = if device.trusted {
                    let mut buttons = Vec::new();
                    if !connected {
                        let connect_id = device.device_id.clone();
                        buttons.push(
                            Button::new(format!("connect-{}", device.device_id))
                                .label("连接")
                                .primary()
                                .small()
                                .loading(self.loading)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.connect_device(connect_id.clone(), cx);
                                    cx.notify();
                                })),
                        );
                    }
                    let revoke_id = device.device_id.clone();
                    let confirming =
                        self.confirm_revoke.as_deref() == Some(device.device_id.as_str());
                    buttons.push(
                        Button::new(format!("revoke-{}", device.device_id))
                            .label(if confirming {
                                "确认撤销"
                            } else {
                                "撤销信任"
                            })
                            .text()
                            .small()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.request_revoke_device(revoke_id.clone(), cx);
                                cx.notify();
                            })),
                    );
                    buttons
                } else {
                    vec![
                        Button::new(format!("pair-{}", device.device_id))
                            .label("发起配对")
                            .primary()
                            .small()
                            .loading(self.loading)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.start_pairing(device_id.clone(), cx);
                                cx.notify();
                            })),
                    ]
                };
                topology = topology
                    .child(Icon::new(IconName::ArrowRight).size_5().text_color(muted))
                    .child(device_card(
                        device.device_name,
                        if connected {
                            "已连接"
                        } else {
                            "局域网设备"
                        },
                        format!("{}:{}", device.addresses.join(", "), device.port),
                        false,
                        device.trusted,
                        actions,
                        &colors,
                    ));
            }
        }

        let mut layout_controls = div().v_flex().gap_2();
        if layout.devices.len() < 2 {
            layout_controls = layout_controls.child(
                Label::new("添加并信任设备后，可在这里调整屏幕相对位置")
                    .text_color(muted)
                    .text_xs(),
            );
        } else {
            for layout_device in layout
                .devices
                .iter()
                .filter(|d| d.device_id != self.device_id)
            {
                let device_name = devices
                    .iter()
                    .find(|device| device.device_id == layout_device.device_id)
                    .map(|device| device.device_name.clone())
                    .or_else(|| {
                        sessions
                            .iter()
                            .find(|session| session.device_id == layout_device.device_id)
                            .map(|session| session.device_name.clone())
                    })
                    .or_else(|| {
                        (layout_device.device_id == self.device_id)
                            .then(|| self.device_name.clone())
                    })
                    .unwrap_or_else(|| layout_device.device_id.clone());
                let left_id = layout_device.device_id.clone();
                let right_id = layout_device.device_id.clone();
                let disable_id = layout_device.device_id.clone();
                layout_controls = layout_controls.child(
                    div()
                        .h_flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .p_3()
                        .rounded(px(10.))
                        .bg(panel_background)
                        .border_1()
                        .border_color(border)
                        .child(
                            div()
                                .v_flex()
                                .gap_0()
                                .child(
                                    Label::new(device_name)
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD),
                                )
                                .child(
                                    Label::new(format!(
                                        "位置 {}, {} · {}×{}{}",
                                        layout_device.x,
                                        layout_device.y,
                                        layout_device.width,
                                        layout_device.height,
                                        if layout_device.enabled {
                                            ""
                                        } else {
                                            " · 已停用"
                                        }
                                    ))
                                    .text_color(muted)
                                    .text_xs(),
                                ),
                        )
                        .child(
                            div()
                                .h_flex()
                                .gap_2()
                                .child(
                                    Button::new(format!(
                                        "layout-disable-{}",
                                        layout_device.device_id
                                    ))
                                    .text()
                                    .small()
                                    .label("停用")
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.move_layout_device(disable_id.clone(), 0, cx);
                                            cx.notify();
                                        },
                                    )),
                                )
                                .child(
                                    Button::new(format!("layout-left-{}", layout_device.device_id))
                                        .text()
                                        .small()
                                        .label("放在左侧")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.move_layout_device(left_id.clone(), -1, cx);
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new(format!(
                                        "layout-right-{}",
                                        layout_device.device_id
                                    ))
                                    .text()
                                    .small()
                                    .label("放在右侧")
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| {
                                            this.move_layout_device(right_id.clone(), 1, cx);
                                            cx.notify();
                                        },
                                    )),
                                ),
                        ),
                );
            }
        }

        let layout_panel = div()
            .flex_1()
            .min_h(px(360.))
            .p_5()
            .v_flex()
            .gap_4()
            .rounded(px(14.))
            .bg(panel_background)
            .border_1()
            .border_color(border)
            .child(
                div()
                    .h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .h_flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(IconName::Frame).size_4().text_color(primary))
                            .child(
                                div()
                                    .v_flex()
                                    .gap_0()
                                    .child(
                                        Label::new(if active_nav == "设备" {
                                            "设备管理"
                                        } else {
                                            "屏幕布局"
                                        })
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD),
                                    )
                                    .child(Label::new("设备关系预览").text_color(muted).text_xs()),
                            ),
                    )
                    .child(Tag::info().small().child(if devices.is_empty() {
                        "等待设备"
                    } else {
                        "局域网已连接"
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .v_flex()
                    .items_center()
                    .justify_center()
                    .gap_4()
                    .rounded(px(10.))
                    .bg(background)
                    .border_1()
                    .border_color(border)
                    .child(topology),
            );
        let layout_panel = layout_panel.child(
            div()
                .v_flex()
                .gap_2()
                .child(
                    Label::new("屏幕相对位置")
                        .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                        .text_sm(),
                )
                .child(layout_controls),
        );

        let mut pending_list = div().v_flex().gap_2();
        if pending_pairings.is_empty() {
            pending_list = pending_list.child(
                div()
                    .h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::CircleCheck)
                            .size_4()
                            .text_color(success),
                    )
                    .child(
                        Label::new("没有待处理的配对请求")
                            .text_color(muted)
                            .text_xs(),
                    ),
            );
        }
        for pairing in pending_pairings {
            let approve_id = pairing.session_id.clone();
            let reject_id = pairing.session_id.clone();
            pending_list = pending_list.child(
                div()
                    .p_3()
                    .v_flex()
                    .gap_2()
                    .rounded(px(10.))
                    .bg(background)
                    .border_1()
                    .border_color(border)
                    .child(
                        div()
                            .h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                Label::new(pairing.device_name)
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD),
                            )
                            .child(
                                Tag::warning()
                                    .small()
                                    .child(format!("比较码 {}", pairing.comparison_code)),
                            ),
                    )
                    .child(
                        div()
                            .h_flex()
                            .gap_2()
                            .child(
                                Button::new(format!("approve-{}", pairing.session_id))
                                    .primary()
                                    .small()
                                    .icon(IconName::Check)
                                    .label("批准")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.decide_pairing(approve_id.clone(), true, cx);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new(format!("reject-{}", pairing.session_id))
                                    .text()
                                    .small()
                                    .icon(IconName::CircleX)
                                    .label("拒绝")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.decide_pairing(reject_id.clone(), false, cx);
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        }

        let mut session_list = div().v_flex().gap_2();
        if sessions.is_empty() {
            session_list = session_list.child(
                div()
                    .h_flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::Network).size_4().text_color(muted))
                    .child(Label::new("当前没有认证会话").text_color(muted).text_xs()),
            );
        }
        for session in sessions {
            session_list = session_list.child(
                div()
                    .h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .h_flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(IconName::Network).size_4().text_color(primary))
                            .child(Label::new(session.device_name)),
                    )
                    .child(Tag::success().small().child(session.state)),
            );
        }

        let bottom_panels = div()
            .h_flex()
            .gap_4()
            .flex_wrap()
            .child(
                div()
                    .flex_1()
                    .min_w(px(280.))
                    .p_5()
                    .v_flex()
                    .gap_3()
                    .rounded(px(14.))
                    .bg(panel_background)
                    .border_1()
                    .border_color(border)
                    .child(
                        div()
                            .h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Icon::new(IconName::CircleCheck)
                                            .size_4()
                                            .text_color(warning),
                                    )
                                    .child(
                                        Label::new("待确认的配对")
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD),
                                    ),
                            )
                            .child(
                                Tag::warning()
                                    .small()
                                    .child(format!("{} 项", pending_count)),
                            ),
                    )
                    .child(pending_list),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(280.))
                    .p_5()
                    .v_flex()
                    .gap_3()
                    .rounded(px(14.))
                    .bg(panel_background)
                    .border_1()
                    .border_color(border)
                    .child(
                        div()
                            .h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .h_flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Icon::new(IconName::Network).size_4().text_color(success),
                                    )
                                    .child(
                                        Label::new("认证会话")
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD),
                                    ),
                            )
                            .child(
                                Tag::success()
                                    .small()
                                    .child(format!("{} 项", session_count)),
                            ),
                    )
                    .child(session_list),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(300.))
                    .p_5()
                    .v_flex()
                    .gap_3()
                    .rounded(px(14.))
                    .bg(panel_background)
                    .border_1()
                    .border_color(border)
                    .child(
                        div()
                            .h_flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(IconName::Plus).size_4().text_color(primary))
                            .child(
                                Label::new("手动连接设备")
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD),
                            ),
                    )
                    .child(
                        Label::new("输入对端 IP，跳过局域网发现")
                            .text_color(muted)
                            .text_xs(),
                    )
                    .child(
                        div()
                            .h_flex()
                            .gap_2()
                            .child(
                                div().flex_1().child(
                                    Input::new(&self.manual_ip)
                                        .small()
                                        .prefix(Icon::new(IconName::Network))
                                        .aria_label("目标设备 IP"),
                                ),
                            )
                            .child(
                                div().w(px(104.)).child(
                                    Input::new(&self.manual_pairing_port)
                                        .small()
                                        .aria_label("配对端口"),
                                ),
                            )
                            .child(
                                div().w(px(104.)).child(
                                    Input::new(&self.manual_session_port)
                                        .small()
                                        .aria_label("会话端口"),
                                ),
                            )
                            .child(
                                Button::new("add-manual-device")
                                    .primary()
                                    .small()
                                    .icon(IconName::Plus)
                                    .label("添加")
                                    .loading(self.loading)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let address = manual_ip.read(cx).value().to_string();
                                        let pairing_port =
                                            manual_pairing_port.read(cx).value().to_string();
                                        let session_port =
                                            manual_session_port.read(cx).value().to_string();
                                        this.add_manual_device(
                                            address,
                                            pairing_port,
                                            session_port,
                                            cx,
                                        );
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(
                        Label::new("可按对端服务配置端口，默认 24800 / 24801")
                            .text_color(muted)
                            .text_xs(),
                    ),
            );

        let clipboard_summary = match clipboard {
            Some(ClipboardData::Text(text)) if text.is_empty() => {
                ("文本剪贴板", "当前为空".to_owned(), "没有可同步的内容")
            }
            Some(ClipboardData::Text(text)) => {
                let preview: String = text.chars().take(180).collect();
                ("文本剪贴板", preview, "内容仅在认证设备之间传输")
            }
            Some(ClipboardData::Image { mime_type, data }) => (
                "图片剪贴板",
                format!("{} · {} KB", mime_type, data.len() / 1024),
                "图片同步通道已准备",
            ),
            Some(ClipboardData::ImageReference { mime_type, size }) => (
                "图片剪贴板",
                format!("{} · {} KB", mime_type, size / 1024),
                "图片已落盘引用，粘贴时按需传输",
            ),
            Some(ClipboardData::Files { files }) => (
                "文件剪贴板",
                format!("{} 个文件", files.len()),
                "文件只会在按需粘贴时传输",
            ),
            None => (
                "本机剪贴板",
                "暂无内容".to_owned(),
                "读取系统剪贴板后会显示在这里",
            ),
        };
        let clipboard_panel = div()
            .flex_1()
            .min_h(px(360.))
            .p_5()
            .v_flex()
            .gap_4()
            .rounded(px(14.))
            .bg(panel_background)
            .border_1()
            .border_color(border)
            .child(
                div()
                    .h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .h_flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(IconName::Copy).size_4().text_color(primary))
                            .child(
                                div()
                                    .v_flex()
                                    .gap_0()
                                    .child(
                                        Label::new("剪贴板中心")
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD),
                                    )
                                    .child(
                                        Label::new("查看本机内容与同步状态")
                                            .text_color(muted)
                                            .text_xs(),
                                    ),
                            ),
                    )
                    .child(
                        Button::new("clear-clipboard")
                            .text()
                            .small()
                            .label("清空本机")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.clear_clipboard(cx);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .v_flex()
                    .gap_3()
                    .p_5()
                    .rounded(px(12.))
                    .bg(background)
                    .border_1()
                    .border_color(border)
                    .child(
                        div()
                            .h_flex()
                            .items_center()
                            .gap_2()
                            .child(Tag::info().small().child(clipboard_summary.0))
                            .child(Label::new(clipboard_summary.2).text_color(muted).text_xs()),
                    )
                    .child(
                        Label::new(clipboard_summary.1)
                            .text_color(foreground)
                            .text_sm(),
                    )
                    .child(
                        Label::new("刷新工作台即可重新读取系统剪贴板")
                            .text_color(muted)
                            .text_xs(),
                    ),
            );
        let clipboard_panel = clipboard_panel.child(
            div()
                .p_5()
                .v_flex()
                .gap_3()
                .rounded(px(12.))
                .bg(background)
                .border_1()
                .border_color(border)
                .child(
                    div()
                        .h_flex()
                        .items_center()
                        .justify_between()
                        .child(Label::new("远端剪贴板").font_weight(gpui_kit::FontWeight::SEMIBOLD))
                        .child(Tag::info().small().child("粘贴时才传输")),
                )
                .child(clipboard_offer_list),
        );

        let files_panel = div()
            .flex_1()
            .min_h(px(360.))
            .p_5()
            .v_flex()
            .gap_4()
            .rounded(px(14.))
            .bg(panel_background)
            .border_1()
            .border_color(border)
            .child(
                div()
                    .h_flex()
                    .items_center()
                    .gap_2()
                    .child(Icon::new(IconName::Folder).size_4().text_color(primary))
                    .child(
                        div()
                            .v_flex()
                            .gap_0()
                            .child(
                                Label::new("文件传输").font_weight(gpui_kit::FontWeight::SEMIBOLD),
                            )
                            .child(Label::new("接收文件的本机目录").text_color(muted).text_xs()),
                    ),
            )
            .child(
                div()
                    .p_5()
                    .v_flex()
                    .gap_2()
                    .rounded(px(12.))
                    .bg(background)
                    .border_1()
                    .border_color(border)
                    .child(Label::new("FreeSync 文件夹").text_color(muted).text_xs())
                    .child(
                        Label::new(transfer_directory)
                            .text_color(foreground)
                            .text_sm(),
                    )
                    .child(
                        Label::new("接收完成后，文件会保存在这个目录")
                            .text_color(muted)
                            .text_xs(),
                    ),
            )
            .child(
                div()
                    .p_5()
                    .v_flex()
                    .gap_3()
                    .rounded(px(12.))
                    .bg(background)
                    .border_1()
                    .border_color(border)
                    .child(
                        div()
                            .h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                Label::new("发送前预览")
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD),
                            )
                            .child(Tag::info().small().child("点击发送后才开始传输")),
                    )
                    .child(
                        Input::new(&file_path)
                            .small()
                            .prefix(Icon::new(IconName::Folder))
                            .aria_label("要发送的文件路径"),
                    )
                    .child(if let Some(preview) = file_preview {
                        let (title, detail) = match preview {
                            Ok((name, size)) => {
                                (name, format!("{} · 磁盘流式传输", format_bytes(size)))
                            }
                            Err(message) => (message, "请检查路径".to_owned()),
                        };
                        div()
                            .h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .v_flex()
                                    .gap_0()
                                    .child(Label::new(title).text_color(foreground))
                                    .child(Label::new(detail).text_color(muted).text_xs()),
                            )
                            .child(
                                Button::new("send-file")
                                    .primary()
                                    .small()
                                    .icon(IconName::ArrowRight)
                                    .label("发送")
                                    .loading(self.loading)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.send_file(file_path_value.clone(), cx);
                                        cx.notify();
                                    })),
                            )
                    } else {
                        div()
                            .h_flex()
                            .items_center()
                            .justify_between()
                            .child(
                                Label::new("输入路径后会显示文件名和大小")
                                    .text_color(muted)
                                    .text_xs(),
                            )
                            .child(
                                Button::new("send-file-empty")
                                    .text()
                                    .small()
                                    .label("发送")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.send_file(file_path_value.clone(), cx);
                                        cx.notify();
                                    })),
                            )
                    }),
            )
            .child(
                div()
                    .h_flex()
                    .items_center()
                    .gap_2()
                    .child(
                        Icon::new(IconName::CircleCheck)
                            .size_4()
                            .text_color(success),
                    )
                    .child(
                        Label::new("文件通道已接入后台服务")
                            .text_color(muted)
                            .text_xs(),
                    ),
            );
        let files_panel = files_panel.child(
            div()
                .p_5()
                .v_flex()
                .gap_3()
                .rounded(px(12.))
                .bg(background)
                .border_1()
                .border_color(border)
                .child(
                    div()
                        .h_flex()
                        .items_center()
                        .justify_between()
                        .child(
                            Label::new("远程文件剪贴板")
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD),
                        )
                        .child(Tag::info().small().child("粘贴时才传输")),
                )
                .child(file_offer_list),
        );

        let settings_identity = div()
            .flex_1()
            .min_w(px(320.))
            .p_4()
            .v_flex()
            .gap_3()
            .rounded(px(12.))
            .bg(background)
            .border_1()
            .border_color(border)
            .shadow_sm()
            .child(
                div()
                    .h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .h_flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(IconName::Cpu).size_4().text_color(primary))
                            .child(
                                Label::new("本机身份").font_weight(gpui_kit::FontWeight::SEMIBOLD),
                            ),
                    )
                    .child(Tag::info().small().child("当前设备")),
            )
            .child(
                div()
                    .v_flex()
                    .gap_1()
                    .child(Label::new(self.device_name.clone()).text_color(foreground))
                    .child(
                        Label::new(format!("设备 ID · {}", self.device_id))
                            .text_color(muted)
                            .text_xs(),
                    ),
            )
            .child(
                div()
                    .h_flex()
                    .items_center()
                    .justify_between()
                    .p_3()
                    .rounded(px(10.))
                    .bg(panel_background)
                    .child(Label::new("连接状态").text_color(muted).text_xs())
                    .child(if self.daemon_online {
                        Tag::success().small().child("后台在线")
                    } else {
                        Tag::danger().small().child("后台离线")
                    }),
            );

        let settings_security = div()
            .flex_1()
            .min_w(px(320.))
            .p_4()
            .v_flex()
            .gap_3()
            .rounded(px(12.))
            .bg(background)
            .border_1()
            .border_color(border)
            .shadow_sm()
            .child(
                div()
                    .h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .h_flex()
                            .items_center()
                            .gap_2()
                            .child(
                                Icon::new(IconName::CircleCheck)
                                    .size_4()
                                    .text_color(success),
                            )
                            .child(
                                Label::new("连接与权限")
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD),
                            ),
                    )
                    .child(Tag::success().small().child("已启用")),
            )
            .child(
                div()
                    .v_flex()
                    .gap_2()
                    .child(
                        div()
                            .h_flex()
                            .items_center()
                            .justify_between()
                            .child(Label::new("配对端口").text_color(muted).text_xs())
                            .child(
                                Label::new(DEFAULT_PAIRING_PORT.to_string()).text_color(foreground),
                            ),
                    )
                    .child(
                        div()
                            .h_flex()
                            .items_center()
                            .justify_between()
                            .child(Label::new("会话端口").text_color(muted).text_xs())
                            .child(
                                Label::new(DEFAULT_SESSION_PORT.to_string()).text_color(foreground),
                            ),
                    )
                    .child(
                        Label::new(
                            "已接入 macOS 键盘、鼠标注入能力。首次使用前请授予辅助功能权限。",
                        )
                        .text_color(muted)
                        .text_xs(),
                    ),
            );

        let settings_panel = div()
            .flex_1()
            .min_h(px(360.))
            .p_5()
            .v_flex()
            .gap_4()
            .rounded(px(14.))
            .bg(panel_background)
            .border_1()
            .border_color(border)
            .child(
                div()
                    .h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .h_flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(IconName::Settings).size_4().text_color(primary))
                            .child(
                                Label::new("运行设置").font_weight(gpui_kit::FontWeight::SEMIBOLD),
                            ),
                    )
                    .child(Tag::info().small().child("只读信息")),
            )
            .child(
                div()
                    .h_flex()
                    .gap_4()
                    .flex_wrap()
                    .child(settings_identity)
                    .child(settings_security),
            );

        let device_management = div()
            .flex_1()
            .min_h(px(360.))
            .p_5()
            .v_flex()
            .gap_4()
            .rounded(px(14.))
            .bg(panel_background)
            .border_1()
            .border_color(border)
            .child(
                div()
                    .h_flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .h_flex()
                            .items_center()
                            .gap_2()
                            .child(Icon::new(IconName::Network).size_4().text_color(primary))
                            .child(
                                Label::new("设备管理").font_weight(gpui_kit::FontWeight::SEMIBOLD),
                            ),
                    )
                    .child(
                        Tag::info()
                            .small()
                            .child(format!("{} 台设备", devices.len())),
                    ),
            )
            .child(if devices.is_empty() {
                div()
                    .flex_1()
                    .min_h(px(240.))
                    .v_flex()
                    .items_center()
                    .justify_center()
                    .gap_3()
                    .rounded(px(12.))
                    .bg(background)
                    .border_1()
                    .border_color(border)
                    .child(Icon::new(IconName::Network).size(px(34.)).text_color(muted))
                    .child(
                        Label::new("还没有发现其他设备")
                            .font_weight(gpui_kit::FontWeight::SEMIBOLD),
                    )
                    .child(
                        Label::new("确认对端已启动 FreeSync，或使用下方 IP 地址手动添加")
                            .text_color(muted)
                            .text_xs(),
                    )
            } else {
                div()
                    .h_flex()
                    .gap_3()
                    .flex_wrap()
                    .children(devices.iter().cloned().map(|device| {
                        let device_id = device.device_id.clone();
                        let connected = self
                            .sessions
                            .iter()
                            .any(|session| session.device_id == device.device_id);
                        let actions = if device.trusted {
                            let mut buttons = Vec::new();
                            if !connected {
                                let connect_id = device.device_id.clone();
                                buttons.push(
                                    Button::new(format!("manage-connect-{}", device.device_id))
                                        .label("连接")
                                        .primary()
                                        .small()
                                        .loading(self.loading)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.connect_device(connect_id.clone(), cx);
                                            cx.notify();
                                        })),
                                );
                            }
                            let revoke_id = device.device_id.clone();
                            let confirming =
                                self.confirm_revoke.as_deref() == Some(device.device_id.as_str());
                            buttons.push(
                                Button::new(format!("manage-revoke-{}", device.device_id))
                                    .label(if confirming {
                                        "确认撤销"
                                    } else {
                                        "撤销信任"
                                    })
                                    .text()
                                    .small()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.request_revoke_device(revoke_id.clone(), cx);
                                        cx.notify();
                                    })),
                            );
                            buttons
                        } else {
                            vec![
                                Button::new(format!("manage-pair-{}", device.device_id))
                                    .label("发起配对")
                                    .primary()
                                    .small()
                                    .loading(self.loading)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.start_pairing(device_id.clone(), cx);
                                        cx.notify();
                                    })),
                            ]
                        };
                        device_card(
                            device.device_name,
                            if connected {
                                "已连接 · 会话活跃"
                            } else {
                                "设备指纹已由后台校验"
                            },
                            format!("{}:{}", device.addresses.join(", "), device.port),
                            false,
                            device.trusted,
                            actions,
                            &colors,
                        )
                    }))
            });

        let error_banner = if let Some(error) = self.error.clone() {
            Alert::error("sync-error", error)
                .title("无法同步设备状态")
                .small()
                .into_any_element()
        } else {
            div().h(px(0.)).into_any_element()
        };

        let main_stage = match active_nav.as_str() {
            "设备" => device_management.into_any_element(),
            "剪贴板" => clipboard_panel.into_any_element(),
            "文件" => files_panel.into_any_element(),
            "设置" => settings_panel.into_any_element(),
            _ => layout_panel.into_any_element(),
        };
        let page_description = match active_nav.as_str() {
            "屏幕布局" => "把设备关系整理清楚，跨设备切换会更稳定",
            "设备" => "管理已发现、已信任和待配对的设备",
            "剪贴板" => "统一管理文本、图片和文件剪贴板",
            "文件" => "预览远端文件，粘贴时按需传输",
            "设置" => "查看本机身份、服务端口与系统权限",
            _ => "FreeSync 设备协同工作台",
        };
        let show_stats = active_nav == "屏幕布局" || active_nav == "设备";

        div()
            .size_full()
            .h_flex()
            .bg(background)
            .text_color(foreground)
            .child(sidebar)
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .overflow_y_scrollbar()
                    .p_6()
                    .v_flex()
                    .gap_5()
                    .child(
                        div()
                            .h_flex()
                            .items_start()
                            .justify_between()
                            .child(
                                div()
                                    .v_flex()
                                    .gap_1()
                                    .child(
                                        Label::new(self.active_nav.clone())
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                            .text_lg(),
                                    )
                                    .child(
                                        Label::new(page_description).text_color(muted).text_xs(),
                                    ),
                            )
                            .child(
                                div()
                                    .h_flex()
                                    .items_center()
                                    .gap_3()
                                    .p_2()
                                    .rounded(px(10.))
                                    .bg(panel_background)
                                    .border_1()
                                    .border_color(border)
                                    .child(
                                        div()
                                            .h_flex()
                                            .items_center()
                                            .gap_2()
                                            .child(div().size(px(8.)).rounded_full().bg(
                                                if self.daemon_online { success } else { danger },
                                            ))
                                            .child(
                                                Label::new(if self.loading {
                                                    "正在同步…".to_owned()
                                                } else {
                                                    self.daemon_status.clone()
                                                })
                                                .text_color(if self.daemon_online {
                                                    success
                                                } else {
                                                    warning
                                                })
                                                .text_xs(),
                                            ),
                                    )
                                    .child(
                                        Button::new("refresh")
                                            .secondary()
                                            .small()
                                            .icon(IconName::RefreshCw)
                                            .label("刷新")
                                            .loading(self.loading)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.refresh_async(
                                                    cx,
                                                    Some("设备列表已刷新".to_owned()),
                                                );
                                                cx.notify();
                                            })),
                                    ),
                            ),
                    )
                    .child(error_banner)
                    .when(show_stats, |this| {
                        this.child(
                            div()
                                .h_flex()
                                .gap_3()
                                .flex_wrap()
                                .child(stat_card(
                                    IconName::Network,
                                    "已发现设备",
                                    devices.len().to_string(),
                                    "局域网",
                                    primary,
                                    &colors,
                                ))
                                .child(stat_card(
                                    IconName::CircleCheck,
                                    "已信任设备",
                                    trusted_count.to_string(),
                                    "安全配对",
                                    success,
                                    &colors,
                                ))
                                .child(stat_card(
                                    IconName::TriangleAlert,
                                    "待处理请求",
                                    pending_count.to_string(),
                                    "需要确认",
                                    warning,
                                    &colors,
                                ))
                                .child(stat_card(
                                    IconName::Network,
                                    "认证会话",
                                    session_count.to_string(),
                                    "当前连接",
                                    success,
                                    &colors,
                                )),
                        )
                    })
                    .child(main_stage)
                    .when(
                        active_nav == "屏幕布局" || active_nav == "设备",
                        |this| this.child(bottom_panels),
                    ),
            )
    }
}
