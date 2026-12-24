use std::{net::IpAddr, path::PathBuf};

use freesync_ipc::{
    ClipboardData, ClipboardOfferInfo, ClipboardOfferKind, DiscoveredDevice, IpcClient,
    LayoutDevice, PendingPairing, RuntimeInfo, ScreenLayout, SessionInfo, TransferDirection,
    TransferInfo, TransferState,
};
use gpui_kit::{
    App, AppContext, Bounds, Context, Entity, Hsla, IntoElement, KeyBinding, Menu, MenuItem,
    ParentElement, Render, Styled, TaskExt, Window, WindowBounds, WindowOptions, actions,
    application,
    base::StyledExt,
    component::{
        ActiveTheme, Disableable, Icon, IconName, Sizable, Theme, ThemeMode,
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
    gpui::{InteractiveElement as _, ObjectFit, StyledImage, img},
    point, px, size,
};

#[path = "view_model.rs"]
mod view_model;
use view_model::{
    Page, Side, active_transfer, daemon_connection_error, device_state, format_bytes,
    initial_window_size, local_clipboard_summary, offer_summary, placed_layout,
    release_control_shortcut, selected_session,
};

const DEFAULT_PAIRING_PORT: u16 = 24800;
const DEFAULT_SESSION_PORT: u16 = 24801;

actions!(
    freesync,
    [
        Quit,
        CloseWindow,
        MinimizeWindow,
        ZoomWindow,
        ToggleFullscreen
    ]
);

fn update_active_window(cx: &mut App, action: impl FnOnce(&mut Window) + 'static) {
    if let Some(window) = cx.active_window() {
        // Global actions run while the event's window is already being updated.
        // Defer the window update until that borrow has been returned to GPUI.
        cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, _| action(window));
        });
    }
}

fn install_window_actions(cx: &mut App) {
    cx.on_action(|_: &Quit, cx| cx.quit());
    cx.on_action(|_: &CloseWindow, cx| {
        update_active_window(cx, |window| window.remove_window());
    });
    cx.on_action(|_: &MinimizeWindow, cx| {
        update_active_window(cx, |window| window.minimize_window());
    });
    cx.on_action(|_: &ZoomWindow, cx| {
        update_active_window(cx, |window| window.zoom_window());
    });
    cx.on_action(|_: &ToggleFullscreen, cx| {
        update_active_window(cx, |window| window.toggle_fullscreen());
    });
    #[cfg(target_os = "macos")]
    cx.bind_keys([
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("cmd-m", MinimizeWindow, None),
        KeyBinding::new("ctrl-cmd-f", ToggleFullscreen, None),
    ]);
    #[cfg(not(target_os = "macos"))]
    cx.bind_keys([
        KeyBinding::new("ctrl-q", Quit, None),
        KeyBinding::new("ctrl-w", CloseWindow, None),
        KeyBinding::new("alt-f4", CloseWindow, None),
        KeyBinding::new("f11", ToggleFullscreen, None),
    ]);
    cx.set_menus([
        Menu::new("FreeSync").items([MenuItem::action("退出 FreeSync", Quit)]),
        Menu::new("窗口").items([
            MenuItem::action("关闭窗口", CloseWindow),
            MenuItem::action("最小化", MinimizeWindow),
            MenuItem::action("缩放", ZoomWindow),
            MenuItem::separator(),
            MenuItem::action("切换全屏", ToggleFullscreen),
        ]),
    ]);
    // The daemon owns sharing independently. Closing the last UI window only
    // exits this process, so a later launch can reconnect to the same service.
    cx.on_window_closed(|cx, _| {
        if cx.windows().is_empty() {
            cx.quit();
        }
    })
    .detach();
}

fn initial_window_options(cx: &App) -> WindowOptions {
    let display = cx.active_display().or_else(|| cx.primary_display());
    let mut options = WindowOptions {
        titlebar: Some(gpui_kit::TitlebarOptions {
            title: Some("FreeSync".into()),
            ..Default::default()
        }),
        window_bounds: Some(WindowBounds::centered(None, size(px(1120.), px(760.)), cx)),
        window_min_size: Some(size(px(980.), px(680.))),
        ..WindowOptions::default()
    };
    if let Some(display) = display {
        let visible = display.visible_bounds();
        let (width, height) =
            initial_window_size(visible.size.width.as_f32(), visible.size.height.as_f32());
        let window_size = size(px(width), px(height));
        options.window_bounds = Some(WindowBounds::Windowed(Bounds::new(
            point(
                visible.origin.x + (visible.size.width - window_size.width) / 2.,
                visible.origin.y + (visible.size.height - window_size.height) / 2.,
            ),
            window_size,
        )));
        options.window_min_size = Some(size(px(980_f32.min(width)), px(680_f32.min(height))));
        options.display_id = Some(display.id());
    }
    options
}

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

pub fn run() {
    let snapshot = UiSnapshot::placeholder();

    application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            Theme::change(ThemeMode::Dark, None, cx);
            install_window_actions(cx);
            let window_options = initial_window_options(cx);

            gpui_kit::open_window(window_options, cx, |window, cx| {
                let view = cx.new(|cx| FreeSyncWindow::new(snapshot, window, cx));
                view.update(cx, |view, cx| {
                    view.refresh_snapshot(cx, None, true);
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
    runtime: Option<RuntimeInfo>,
    transfers: Vec<TransferInfo>,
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
            runtime: None,
            transfers: Vec::new(),
            layout: ScreenLayout::default(),
            error: None,
        }
    }

    fn load(start_daemon: bool) -> Self {
        let connection = if start_daemon {
            freesync_ipc::service::connect_or_start("freesync-ui")
        } else {
            IpcClient::connect("freesync-ui")
        };
        match connection {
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
                let runtime = match client.get_runtime_info() {
                    Ok(runtime) => Some(runtime),
                    Err(error) => {
                        errors.push(error.to_string());
                        None
                    }
                };
                let transfers = match client.list_transfers() {
                    Ok(transfers) => transfers,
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
                    runtime,
                    transfers,
                    layout,
                    error: (!errors.is_empty()).then(|| errors.join(" · ")),
                }
            }
            Err(error) => Self {
                daemon_online: false,
                daemon_status: if start_daemon {
                    "后台服务启动失败".to_owned()
                } else {
                    "后台服务离线".to_owned()
                },
                device_name: "本机".to_owned(),
                device_id: "local".to_owned(),
                devices: Vec::new(),
                pending_pairings: Vec::new(),
                sessions: Vec::new(),
                clipboard: None,
                clipboard_offers: Vec::new(),
                transfer_directory: "不可用".to_owned(),
                runtime: None,
                transfers: Vec::new(),
                layout: ScreenLayout::default(),
                error: daemon_connection_error(&error, start_daemon),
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
    runtime: Option<RuntimeInfo>,
    transfers: Vec<TransferInfo>,
    layout: ScreenLayout,
    notice: String,
    notice_error: bool,
    error: Option<String>,
    watch_error: Option<String>,
    loading: bool,
    confirm_revoke: Option<String>,
    active_nav: Page,
    selected_session_id: Option<String>,
    show_advanced_sender: bool,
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
            runtime: snapshot.runtime,
            transfers: snapshot.transfers,
            layout: snapshot.layout,
            notice: String::new(),
            notice_error: false,
            error: snapshot.error,
            watch_error: None,
            loading: false,
            confirm_revoke: None,
            active_nav: Page::Overview,
            selected_session_id: None,
            show_advanced_sender: false,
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
        self.runtime = snapshot.runtime;
        self.transfers = snapshot.transfers;
        if selected_session(&self.sessions, self.selected_session_id.as_deref()).is_none() {
            self.selected_session_id = None;
        }
        self.layout = snapshot.layout;
        self.error = snapshot.error;
        self.watch_error = None;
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
                        // Status proves liveness. Optional metadata from a legacy or
                        // partially failing daemon must not trigger full refreshes.
                        ipc.get_status_info()?;
                        let data = (|| {
                            Ok::<_, std::io::Error>((
                                ipc.list_pending_pairings()?,
                                ipc.list_sessions()?,
                                ipc.list_clipboard_offers()?,
                                ipc.list_transfers()?,
                                ipc.get_runtime_info()?,
                                ipc.list_devices()?,
                                ipc.get_layout()?,
                            ))
                        })();
                        Ok::<_, std::io::Error>((ipc, data))
                    })
                    .await;
                let updates = match result {
                    Ok((ipc, data)) => {
                        client = data.as_ref().ok().map(|_| ipc);
                        Some(data.map_err(|error| error.to_string()))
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
                        let Some(data) = updates else { return; };
                        let (pending, sessions, offers, transfers, runtime, devices, layout) = match data {
                            Ok(data) => {
                                if view.watch_error.take().is_some() { cx.notify(); }
                                data
                            }
                            Err(error) => {
                                let message = format!("后台服务在线，但部分状态不可用。若刚完成升级，请退出旧版后台后重新启动。{error}");
                                if view.watch_error.as_ref() != Some(&message) {
                                    view.watch_error = Some(message);
                                    cx.notify();
                                }
                                return;
                            }
                        };
                        if view.pending_pairings != pending
                            || view.sessions != sessions
                            || view.clipboard_offers != offers
                            || view.transfers != transfers
                            || view.runtime.as_ref() != Some(&runtime)
                            || view.devices != devices
                            || view.layout != layout
                        {
                            view.pending_pairings = pending;
                            view.sessions = sessions;
                            view.clipboard_offers = offers;
                            view.transfers = transfers;
                            view.runtime = Some(runtime);
                            if selected_session(&view.sessions, view.selected_session_id.as_deref())
                                .is_none()
                            {
                                view.selected_session_id = None;
                            }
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
        self.refresh_snapshot(cx, success_notice, false);
    }

    fn refresh_snapshot(
        &mut self,
        cx: &mut Context<Self>,
        success_notice: Option<String>,
        start_daemon: bool,
    ) {
        if self.loading {
            return;
        }
        self.confirm_revoke = None;
        self.loading = true;
        let task = cx.background_spawn(async move { UiSnapshot::load(start_daemon) });
        cx.spawn(async move |this, cx| {
            let snapshot = task.await;
            let _ = this.update(cx, |view, cx| {
                view.apply_snapshot(snapshot);
                if let Some(notice) = success_notice {
                    view.notice = notice;
                    view.notice_error = false;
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
            self.notice_error = true;
            self.notice = "请输入目标设备 IP".to_owned();
            return;
        }
        if address.parse::<IpAddr>().is_err() {
            self.notice_error = true;
            self.notice = "IP 地址格式不正确".to_owned();
            return;
        }
        let pairing_port = match pairing_port.trim().parse::<u16>() {
            Ok(port) if port > 0 => port,
            _ => {
                self.notice_error = true;
                self.notice = "配对端口格式不正确".to_owned();
                return;
            }
        };
        let session_port = match session_port.trim().parse::<u16>() {
            Ok(port) if port > 0 => port,
            _ => {
                self.notice_error = true;
                self.notice = "会话端口格式不正确".to_owned();
                return;
            }
        };
        if self.loading {
            return;
        }
        self.confirm_revoke = None;
        self.loading = true;
        self.notice_error = false;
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
                view.notice_error = result.is_err();
                view.notice = match result {
                    Ok(device) => format!(
                        "已添加 {}，请发起配对并在两端核对比较码",
                        device.device_name
                    ),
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
        self.notice_error = false;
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
                view.notice_error = result.is_err();
                view.notice = match result {
                    Ok(()) => "配对请求已发起。请在两台设备核对比较码，并分别批准".to_owned(),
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
        self.notice_error = false;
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
                view.notice_error = result.is_err();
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
        self.notice_error = false;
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
                view.notice_error = result.is_err();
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
        self.notice_error = false;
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
                view.notice_error = result.is_err();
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
            self.notice_error = false;
            self.notice = "再次点击确认撤销信任".to_owned();
            cx.notify();
        }
    }

    fn clear_clipboard(&mut self, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.notice_error = false;
        self.notice = "正在清空本机剪贴板…".to_owned();
        let task = cx.background_spawn(async {
            IpcClient::connect("freesync-ui").and_then(|mut client| client.clear_clipboard())
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.loading = false;
                view.notice_error = result.is_err();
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

    fn set_sharing_paused(&mut self, paused: bool, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.notice_error = false;
        self.notice = if paused {
            "正在暂停共享…"
        } else {
            "正在恢复共享…"
        }
        .into();
        let task = cx.background_spawn(async move {
            IpcClient::connect("freesync-ui")
                .and_then(|mut client| client.set_sharing_paused(paused))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.loading = false;
                view.notice_error = result.is_err();
                view.notice = match result {
                    Ok(()) => if paused {
                        "已暂停共享，信任与布局已保留"
                    } else {
                        "已恢复共享，正在等待设备连接"
                    }
                    .into(),
                    Err(error) => format!("更新共享状态失败 · {error}"),
                };
                view.refresh_async(cx, None);
                cx.notify();
            });
        })
        .detach();
    }

    fn cancel_transfer(&mut self, transfer: TransferInfo, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.notice_error = false;
        self.notice = "正在取消传输…".into();
        let task = cx.background_spawn(async move {
            IpcClient::connect("freesync-ui").and_then(|mut client| {
                client.cancel_transfer(
                    &transfer.session_id,
                    &transfer.transfer_id,
                    transfer.direction,
                )
            })
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.loading = false;
                view.notice_error = result.is_err();
                view.notice = match result {
                    Ok(()) => "已取消传输".into(),
                    Err(error) => format!("取消传输失败 · {error}"),
                };
                view.refresh_async(cx, None);
                cx.notify();
            });
        })
        .detach();
    }

    fn choose_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let picker = cx.prompt_for_paths(gpui_kit::gpui::PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("选择要发送的文件".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = picker.await;
            let _ = this.update_in(cx, |view, window, cx| {
                match result {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.first() {
                            let value = path.to_string_lossy().into_owned();
                            view.file_path
                                .update(cx, |input, cx| input.set_value(value.clone(), window, cx));
                            view.sync_file_preview(&value, cx);
                        }
                    }
                    Ok(Ok(None)) => {}
                    Ok(Err(error)) => {
                        view.notice_error = true;
                        view.notice = format!("无法选择文件 · {error}");
                    }
                    Err(error) => {
                        view.notice_error = true;
                        view.notice = format!("文件选择器未完成 · {error}");
                    }
                }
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
            self.notice_error = true;
            self.notice = "请输入要发送的文件路径".to_owned();
            return;
        }
        let Some(session_id) =
            selected_session(&self.sessions, self.selected_session_id.as_deref())
                .map(|session| session.session_id.clone())
        else {
            self.notice_error = true;
            self.notice = "请选择接收设备，再发送文件".to_owned();
            return;
        };
        self.loading = true;
        self.notice_error = false;
        self.notice = "正在准备文件传输…".to_owned();
        let task = cx.background_spawn(async move {
            IpcClient::connect("freesync-ui")
                .and_then(|mut client| client.send_file(&session_id, &path))
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.loading = false;
                view.notice_error = result.is_err();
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

    fn paste_clipboard_offer(&mut self, offer: ClipboardOfferInfo, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        self.loading = true;
        self.notice_error = false;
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
                view.notice_error = result.is_err();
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

    fn move_layout_device(&mut self, device_id: String, side: Side, cx: &mut Context<Self>) {
        if self.loading {
            return;
        }
        let next_layout =
            match placed_layout(&self.effective_layout(), &self.device_id, &device_id, side)
                .and_then(|layout| {
                    layout.validate()?;
                    Ok(layout)
                }) {
                Ok(layout) => layout,
                Err(error) => {
                    self.notice_error = true;
                    self.notice = error;
                    cx.notify();
                    return;
                }
            };
        self.loading = true;
        self.notice_error = false;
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
                view.notice_error = result.is_err();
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
fn panel(
    title: impl Into<String>,
    description: impl Into<String>,
    colors: &UiColors,
) -> gpui_kit::gpui::Stateful<gpui_kit::gpui::Div> {
    let title = title.into();
    div()
        .id(format!("panel-{title}"))
        .w_full()
        .min_w(px(0.))
        .flex_shrink_0()
        .v_flex()
        .gap_4()
        .p_5()
        .rounded(px(14.))
        .bg(colors.panel)
        .border_1()
        .border_color(colors.border)
        .child(
            div()
                .v_flex()
                .gap_1()
                .child(Label::new(title).font_weight(gpui_kit::FontWeight::SEMIBOLD))
                .child(
                    Label::new(description.into())
                        .text_color(colors.muted)
                        .text_sm(),
                ),
        )
}

fn empty_state(
    icon: IconName,
    title: &str,
    detail: &str,
    colors: &UiColors,
) -> gpui_kit::gpui::Stateful<gpui_kit::gpui::Div> {
    div()
        .id(format!("empty-{title}"))
        .w_full()
        .min_h(px(152.))
        .v_flex()
        .gap_3()
        .items_center()
        .justify_center()
        .p_5()
        .rounded(px(10.))
        .bg(colors.background)
        .child(Icon::new(icon).size(px(28.)).text_color(colors.muted))
        .child(Label::new(title.to_owned()).font_weight(gpui_kit::FontWeight::MEDIUM))
        .child(
            Label::new(detail.to_owned())
                .text_color(colors.muted)
                .text_sm(),
        )
}

fn info_row(
    label: &str,
    value: impl Into<String>,
    colors: &UiColors,
) -> gpui_kit::gpui::Stateful<gpui_kit::gpui::Div> {
    div()
        .id(format!("info-{label}"))
        .w_full()
        .min_w(px(0.))
        .v_flex()
        .gap_1()
        .child(
            Label::new(label.to_owned())
                .text_color(colors.muted)
                .text_xs(),
        )
        .child(
            Label::new(value.into())
                .w_full()
                .whitespace_normal()
                .text_sm(),
        )
}

fn metric(
    label: &str,
    value: impl Into<String>,
    colors: &UiColors,
) -> gpui_kit::gpui::Stateful<gpui_kit::gpui::Div> {
    div()
        .id(format!("metric-{label}"))
        .flex_1()
        .min_w(px(155.))
        .v_flex()
        .gap_2()
        .p_4()
        .rounded(px(12.))
        .bg(colors.panel)
        .border_1()
        .border_color(colors.border)
        .child(
            Label::new(value.into())
                .text_lg()
                .font_weight(gpui_kit::FontWeight::SEMIBOLD),
        )
        .child(
            Label::new(label.to_owned())
                .text_color(colors.muted)
                .text_sm(),
        )
}

fn fingerprint(key: &[u8; 32]) -> String {
    key.chunks(4)
        .map(|part| {
            part.iter()
                .map(|byte| format!("{byte:02X}"))
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

impl FreeSyncWindow {
    fn navigate_button(
        &self,
        id: &'static str,
        label: &'static str,
        page: Page,
        cx: &Context<Self>,
    ) -> Button {
        Button::new(id)
            .label(label)
            .primary()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.active_nav = page;
                this.confirm_revoke = None;
                cx.notify();
            }))
    }

    fn overview_page(&self, colors: &UiColors, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let connected = !self.sessions.is_empty();
        let paused = self
            .runtime
            .as_ref()
            .is_some_and(|runtime| runtime.sharing_paused);
        let title = if paused {
            "按你的节奏，随时继续"
        } else if connected {
            "设备已连接，继续你的工作"
        } else {
            "让设备一起工作"
        };
        let detail = if paused {
            "共享已暂停，设备信任和屏幕方位会保留。恢复后会重新连接你的设备。"
        } else if connected {
            "复制文本、图片或文件，然后在另一台设备的目标应用中粘贴。设置屏幕方位后，还可以跨屏使用键鼠。"
        } else {
            "在两台设备启动 FreeSync，完成一次安全配对。以后可在同一局域网内重新连接。"
        };
        let mut page = div()
            .v_flex()
            .gap_5()
            .child(
                panel(title, detail, colors).child(
                    div()
                        .h_flex()
                        .gap_3()
                        .flex_wrap()
                        .child(if paused {
                            Button::new("overview-resume")
                                .label("恢复跨设备共享")
                                .primary()
                                .disabled(self.loading || !self.daemon_online)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.set_sharing_paused(false, cx);
                                    cx.notify();
                                }))
                        } else {
                            self.navigate_button(
                                "overview-connect",
                                if connected {
                                    "调整屏幕布局"
                                } else {
                                    "连接第一台设备"
                                },
                                if connected {
                                    Page::Layout
                                } else {
                                    Page::Devices
                                },
                                cx,
                            )
                        })
                        .child(
                            Button::new("overview-clipboard")
                                .label("查看共享剪贴板")
                                .secondary()
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.active_nav = Page::Clipboard;
                                    cx.notify();
                                })),
                        ),
                ),
            )
            .child(
                div()
                    .h_flex()
                    .gap_3()
                    .flex_wrap()
                    .child(metric(
                        "当前已连接",
                        format!("{} 台设备", self.sessions.len()),
                        colors,
                    ))
                    .child(metric("发现的设备", self.devices.len().to_string(), colors))
                    .child(metric(
                        "可按需获取的内容",
                        self.clipboard_offers.len().to_string(),
                        colors,
                    )),
            );
        if !connected && !paused {
            let mut guide = panel(
                "开始使用",
                "配对完成后，连接与布局各有清晰的状态提示",
                colors,
            );
            for (number, title, detail, destination) in [
                (
                    "1",
                    "发现并配对设备",
                    "两端核对相同的比较码，分别批准配对。搜索不到时，可用 IP 地址添加。",
                    Page::Devices,
                ),
                (
                    "2",
                    "安排屏幕方位",
                    "选择左侧、右侧、上方或下方，鼠标越过相应边缘切换设备。",
                    Page::Layout,
                ),
                (
                    "3",
                    "复制，然后粘贴",
                    "文本、图片、文件沿用相同操作，远端内容会先提供预览。",
                    Page::Clipboard,
                ),
            ] {
                guide = guide.child(
                    div()
                        .id(format!("guide-{number}"))
                        .h_flex()
                        .items_center()
                        .gap_4()
                        .child(
                            div()
                                .size(px(30.))
                                .rounded_full()
                                .bg(colors.background)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(Label::new(number)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .v_flex()
                                .gap_1()
                                .child(Label::new(title))
                                .child(Label::new(detail).text_color(colors.muted).text_sm()),
                        )
                        .child(
                            Button::new(format!("guide-{number}"))
                                .label("前往")
                                .text()
                                .small()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.active_nav = destination;
                                    cx.notify();
                                })),
                        ),
                );
            }
            page = page.child(guide);
        } else if connected {
            let mut connections = panel("正在协同的设备", "连接状态由后台服务实时提供", colors);
            for session in &self.sessions {
                connections = connections.child(
                    div()
                        .id(format!("session-{}", session.session_id))
                        .h_flex()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .child(
                            div()
                                .h_flex()
                                .flex_1()
                                .min_w(px(0.))
                                .gap_3()
                                .items_center()
                                .child(
                                    Icon::new(IconName::Network)
                                        .size_5()
                                        .text_color(colors.success),
                                )
                                .child(
                                    Label::new(session.device_name.clone())
                                        .flex_1()
                                        .min_w(px(0.)),
                                ),
                        )
                        .child(Tag::success().small().child("已连接")),
                );
            }
            page = page.child(connections);
        }
        if let Some(runtime) = &self.runtime {
            for (title, feature) in [
                ("键鼠控制", &runtime.input_capture),
                ("粘贴快捷键", &runtime.paste_capture),
            ] {
                if !feature.ready {
                    page = page.child(
                        panel(format!("{title}需要处理"), feature.message.clone(), colors).child(
                            self.navigate_button(
                                if title == "键鼠控制" {
                                    "input-help"
                                } else {
                                    "paste-help"
                                },
                                "查看诊断与恢复",
                                Page::Settings,
                                cx,
                            ),
                        ),
                    );
                }
            }
        }
        page.into_any_element()
    }

    fn devices_page(&self, colors: &UiColors, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let mut page = div().v_flex().gap_5();
        if !self.pending_pairings.is_empty() {
            let mut pending = panel(
                "核对并批准配对",
                "请亲自核对两端的设备名称与比较码。只有完全相同才批准，两台设备都需要确认。",
                colors,
            );
            for pairing in &self.pending_pairings {
                let approve_id = pairing.session_id.clone();
                let reject_id = pairing.session_id.clone();
                pending = pending.child(
                    div()
                        .id(format!("pairing-{}", pairing.session_id))
                        .v_flex()
                        .gap_3()
                        .p_4()
                        .rounded(px(10.))
                        .border_1()
                        .border_color(colors.warning)
                        .child(
                            div()
                                .h_flex()
                                .justify_between()
                                .flex_wrap()
                                .gap_4()
                                .child(
                                    div()
                                        .v_flex()
                                        .flex_1()
                                        .min_w(px(180.))
                                        .gap_2()
                                        .child(
                                            Label::new(pairing.device_name.clone())
                                                .w_full()
                                                .whitespace_normal()
                                                .font_weight(gpui_kit::FontWeight::SEMIBOLD),
                                        )
                                        .child(
                                            Label::new(pairing.comparison_code.clone())
                                                .text_lg()
                                                .text_color(colors.primary),
                                        ),
                                )
                                .child(
                                    div()
                                        .h_flex()
                                        .flex_shrink_0()
                                        .flex_wrap()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            Button::new(format!("approve-{approve_id}"))
                                                .label("比较码相同，批准")
                                                .primary()
                                                .disabled(self.loading || !self.daemon_online)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.decide_pairing(
                                                        approve_id.clone(),
                                                        true,
                                                        cx,
                                                    );
                                                    cx.notify();
                                                })),
                                        )
                                        .child(
                                            Button::new(format!("reject-{reject_id}"))
                                                .label("拒绝")
                                                .secondary()
                                                .disabled(self.loading || !self.daemon_online)
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.decide_pairing(
                                                        reject_id.clone(),
                                                        false,
                                                        cx,
                                                    );
                                                    cx.notify();
                                                })),
                                        ),
                                ),
                        )
                        .child(info_row("设备 ID", pairing.device_id.clone(), colors))
                        .child(info_row(
                            "身份公钥",
                            fingerprint(&pairing.public_key),
                            colors,
                        )),
                );
            }
            page = page.child(pending);
        }
        let mut devices = panel(
            "你的设备",
            "发现、信任与连接是独立状态。已信任设备可以再次连接，撤销信任会断开会话。",
            colors,
        );
        devices = devices.child(
            div()
                .h_flex()
                .gap_3()
                .items_center()
                .p_3()
                .rounded(px(10.))
                .bg(colors.background)
                .child(Icon::new(IconName::Cpu).size_5().text_color(colors.primary))
                .child(
                    div()
                        .flex_1()
                        .v_flex()
                        .gap_1()
                        .child(Label::new(self.device_name.clone()))
                        .child(
                            Label::new(self.device_id.clone())
                                .text_xs()
                                .text_color(colors.muted),
                        ),
                )
                .child(Tag::info().small().child("本机")),
        );
        if self.devices.is_empty() {
            devices = devices.child(empty_state(
                IconName::Network,
                "还没有发现其他设备",
                "确认两端在同一局域网，并已启动 FreeSync。也可以使用下方 IP 地址添加。",
                colors,
            ));
        }
        for device in &self.devices {
            let connected = self
                .sessions
                .iter()
                .any(|s| s.device_id == device.device_id);
            let mut actions = div()
                .h_flex()
                .flex_wrap()
                .flex_shrink_0()
                .items_center()
                .gap_2();
            if device.trusted {
                if !connected {
                    let id = device.device_id.clone();
                    actions = actions.child(
                        Button::new(format!("connect-{id}"))
                            .label("连接")
                            .primary()
                            .small()
                            .disabled(self.loading || !self.daemon_online)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.connect_device(id.clone(), cx);
                                cx.notify();
                            })),
                    );
                }
                let id = device.device_id.clone();
                let confirming = self.confirm_revoke.as_deref() == Some(id.as_str());
                actions = actions.child(
                    Button::new(format!("revoke-{id}"))
                        .label(if confirming {
                            "确认撤销并断开"
                        } else {
                            "撤销信任"
                        })
                        .text()
                        .small()
                        .disabled(self.loading || !self.daemon_online)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.request_revoke_device(id.clone(), cx);
                            cx.notify();
                        })),
                );
                if confirming {
                    actions = actions.child(
                        Button::new(format!("cancel-revoke-{}", device.device_id))
                            .label("取消")
                            .text()
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.confirm_revoke = None;
                                this.notice.clear();
                                cx.notify();
                            })),
                    );
                }
            } else {
                let id = device.device_id.clone();
                actions = actions.child(
                    Button::new(format!("pair-{id}"))
                        .label("发起配对")
                        .primary()
                        .small()
                        .disabled(self.loading || !self.daemon_online)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.start_pairing(id.clone(), cx);
                            cx.notify();
                        })),
                );
            }
            devices = devices.child(
                div()
                    .id(format!("device-{}", device.device_id))
                    .v_flex()
                    .gap_3()
                    .p_4()
                    .rounded(px(10.))
                    .border_1()
                    .border_color(colors.border)
                    .child(
                        div()
                            .h_flex()
                            .items_center()
                            .justify_between()
                            .flex_wrap()
                            .gap_3()
                            .child(
                                div()
                                    .v_flex()
                                    .flex_1()
                                    .min_w(px(180.))
                                    .gap_1()
                                    .child(
                                        Label::new(device.device_name.clone())
                                            .w_full()
                                            .whitespace_normal()
                                            .font_weight(gpui_kit::FontWeight::SEMIBOLD),
                                    )
                                    .child(
                                        Label::new(device_state(device.trusted, connected))
                                            .text_sm()
                                            .text_color(if connected {
                                                colors.success
                                            } else {
                                                colors.muted
                                            }),
                                    ),
                            )
                            .child(actions),
                    )
                    .child(
                        Label::new(format!(
                            "{} · 配对 {} · 会话 {}",
                            device.addresses.join(" / "),
                            device.port,
                            device.session_port
                        ))
                        .text_xs()
                        .text_color(colors.muted),
                    )
                    .child(info_row("设备 ID", device.device_id.clone(), colors)),
            );
        }
        let ip = self.manual_ip.clone();
        let pairing = self.manual_pairing_port.clone();
        let session = self.manual_session_port.clone();
        page.child(devices).child(panel("通过 IP 添加设备", "自动发现不可用时，输入对端 IP 和其“设置与诊断”显示的端口。添加后仍需在两端确认配对。", colors)
            .child(Input::new(&self.manual_ip).w_full())
            .child(div().h_flex().gap_3()
                .child(div().flex_1().v_flex().gap_1().child(Label::new("配对端口").text_xs().text_color(colors.muted)).child(Input::new(&self.manual_pairing_port)))
                .child(div().flex_1().v_flex().gap_1().child(Label::new("会话端口").text_xs().text_color(colors.muted)).child(Input::new(&self.manual_session_port)))
                .child(Button::new("add-manual").label("添加设备").primary().disabled(self.loading || !self.daemon_online)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let ip = ip.read(cx).value().to_string();
                        let pairing = pairing.read(cx).value().to_string();
                        let session = session.read(cx).value().to_string();
                        this.add_manual_device(ip, pairing, session, cx); cx.notify();
                    }))))).into_any_element()
    }

    fn device_label(&self, id: &str) -> String {
        if id == self.device_id {
            return format!("{} · 本机", self.device_name);
        }
        self.sessions
            .iter()
            .find(|s| s.device_id == id)
            .map(|s| s.device_name.clone())
            .or_else(|| {
                self.devices
                    .iter()
                    .find(|d| d.device_id == id)
                    .map(|d| d.device_name.clone())
            })
            .unwrap_or_else(|| id.to_owned())
    }

    fn layout_page(&self, colors: &UiColors, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let layout = self.effective_layout();
        let mut drawing = div()
            .w_full()
            .h(px(280.))
            .relative()
            .overflow_hidden()
            .rounded(px(10.))
            .bg(colors.background);
        let enabled = layout
            .devices
            .iter()
            .filter(|d| d.enabled)
            .collect::<Vec<_>>();
        if !enabled.is_empty() {
            let min_x = enabled.iter().map(|d| i64::from(d.x)).min().unwrap_or(0);
            let min_y = enabled.iter().map(|d| i64::from(d.y)).min().unwrap_or(0);
            let max_x = enabled
                .iter()
                .map(|d| i64::from(d.x) + i64::from(d.width))
                .max()
                .unwrap_or(1920);
            let max_y = enabled
                .iter()
                .map(|d| i64::from(d.y) + i64::from(d.height))
                .max()
                .unwrap_or(1080);
            let scale = (600. / (max_x - min_x).max(1) as f32)
                .min(220. / (max_y - min_y).max(1) as f32)
                .min(0.12);
            for screen in enabled {
                let local = screen.device_id == self.device_id;
                let online = local
                    || self
                        .sessions
                        .iter()
                        .any(|s| s.device_id == screen.device_id);
                drawing = drawing.child(
                    div()
                        .id(format!("screen-{}", screen.device_id))
                        .absolute()
                        .left(px(24. + (i64::from(screen.x) - min_x) as f32 * scale))
                        .top(px(25. + (i64::from(screen.y) - min_y) as f32 * scale))
                        .w(px((screen.width as f32 * scale - 6.).max(42.)))
                        .h(px((screen.height as f32 * scale - 6.).max(38.)))
                        .p_3()
                        .v_flex()
                        .gap_2()
                        .items_center()
                        .justify_center()
                        .rounded(px(8.))
                        .border_2()
                        .border_color(if local {
                            colors.primary
                        } else if online {
                            colors.success
                        } else {
                            colors.muted
                        })
                        .bg(colors.panel)
                        .child(
                            Icon::new(if local {
                                IconName::Cpu
                            } else {
                                IconName::Network
                            })
                            .size_5()
                            .text_color(if local {
                                colors.primary
                            } else {
                                colors.success
                            }),
                        )
                        .child(Label::new(self.device_label(&screen.device_id)).text_xs())
                        .child(
                            Label::new(if online {
                                format!("布局 {} × {}", screen.width, screen.height)
                            } else {
                                "未连接".to_owned()
                            })
                            .text_xs()
                            .text_color(colors.muted),
                        ),
                );
            }
        }
        let mut page = div().v_flex().gap_5().child(
            panel(
                "屏幕方位",
                "当前支持设备主屏之间切换。示意图采用布局单位，位置会自动保存，离线设备连接后生效。",
                colors,
            )
            .child(drawing),
        );
        let peers = layout
            .devices
            .iter()
            .filter(|d| d.device_id != self.device_id)
            .collect::<Vec<_>>();
        if peers.is_empty() {
            page = page.child(
                panel(
                    "添加一块屏幕",
                    "连接设备后，在这里选择其相对本机的方位",
                    colors,
                )
                .child(self.navigate_button(
                    "layout-connect",
                    "前往连接设备",
                    Page::Devices,
                    cx,
                )),
            );
        } else {
            let local = layout
                .devices
                .iter()
                .find(|d| d.device_id == self.device_id);
            let mut positions = panel(
                "安排设备位置",
                "将设备放到与桌面一致的方位。同一区域已有设备时，原设备会停用，可随时重新安排。",
                colors,
            );
            for peer in peers {
                let selected = if !peer.enabled {
                    Side::Disabled
                } else if let Some(local) = local {
                    if peer.x < local.x {
                        Side::Left
                    } else if peer.x > local.x {
                        Side::Right
                    } else if peer.y < local.y {
                        Side::Above
                    } else {
                        Side::Below
                    }
                } else {
                    Side::Disabled
                };
                let mut buttons = div().h_flex().gap_2().flex_wrap();
                for side in Side::ALL {
                    let id = peer.device_id.clone();
                    buttons = buttons.child(
                        Button::new(format!("place-{id}-{side:?}"))
                            .label(side.label())
                            .secondary()
                            .small()
                            .toggled(side == selected)
                            .disabled(self.loading || !self.daemon_online)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.move_layout_device(id.clone(), side, cx);
                                cx.notify();
                            })),
                    );
                }
                positions = positions.child(
                    div()
                        .id(format!("position-{}", peer.device_id))
                        .v_flex()
                        .gap_3()
                        .p_3()
                        .rounded(px(10.))
                        .bg(colors.background)
                        .child(Label::new(self.device_label(&peer.device_id)))
                        .child(buttons),
                );
            }
            page = page.child(positions);
        }
        page.child(panel("使用提示", format!("当前跨设备控制使用两端主屏。先允许系统输入控制，再移动鼠标越过已设置的主屏边缘。按 {} 可立即将控制权收回本机。", release_control_shortcut(cfg!(target_os = "macos"))), colors)).into_any_element()
    }

    fn clipboard_page(&self, colors: &UiColors, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let mut remote = panel(
            "远端剪贴板",
            "在源设备复制后，这里会显示预览。通常可直接在目标应用按 Ctrl + V 或 ⌘ V，也可先点“准备粘贴”。",
            colors,
        );
        if self.clipboard_offers.is_empty() {
            remote = remote.child(empty_state(
                IconName::Copy,
                "等待远端复制内容",
                "复制文本、图片或文件。会话连接后，预览会自动出现。",
                colors,
            ));
        }
        for offer in &self.clipboard_offers {
            let (kind, detail) = offer_summary(&offer.kind);
            let action = offer.clone();
            remote = remote.child(
                div()
                    .id(format!("offer-{}-{}", offer.session_id, offer.offer_id))
                    .v_flex()
                    .gap_3()
                    .p_4()
                    .rounded(px(10.))
                    .bg(colors.background)
                    .child(
                        div()
                            .h_flex()
                            .items_center()
                            .justify_between()
                            .flex_wrap()
                            .gap_3()
                            .child(
                                div()
                                    .h_flex()
                                    .flex_1()
                                    .min_w(px(180.))
                                    .gap_2()
                                    .items_center()
                                    .child(Tag::info().small().child(kind))
                                    .child(
                                        Label::new(offer.device_name.clone())
                                            .flex_1()
                                            .min_w(px(0.)),
                                    ),
                            )
                            .child(
                                Button::new(format!(
                                    "paste-{}-{}",
                                    offer.session_id, offer.offer_id
                                ))
                                .label("准备粘贴")
                                .primary()
                                .small()
                                .disabled(self.loading || !self.daemon_online)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.paste_clipboard_offer(action.clone(), cx);
                                        cx.notify();
                                    },
                                )),
                            ),
                    )
                    .child(Label::new(detail).text_sm().text_color(colors.muted)),
            );
        }
        let (kind, local_detail) = local_clipboard_summary(self.clipboard.as_ref());
        let local = panel(
            "本机剪贴板",
            "此预览来自最近一次刷新。后台会持续分享新的复制内容，空闲轮询不会反复读取图片。",
            colors,
        )
        .child(div().h_flex().child(Tag::info().small().child(kind)))
        .child(Label::new(local_detail).text_sm())
        .child(
            div()
                .h_flex()
                .gap_2()
                .child(
                    Button::new("refresh-clipboard")
                        .label("刷新预览")
                        .secondary()
                        .small()
                        .disabled(self.loading || !self.daemon_online)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.refresh_async(cx, Some("剪贴板预览已刷新".into()));
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("clear-clipboard")
                        .label("清空本机剪贴板")
                        .text()
                        .small()
                        .disabled(self.loading || !self.daemon_online)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.clear_clipboard(cx);
                            cx.notify();
                        })),
                ),
        );
        let mut page = div()
            .v_flex()
            .gap_5()
            .child(remote)
            .child(self.transfers_panel(colors, cx))
            .child(local)
            .child(
                Button::new("toggle-advanced")
                    .label(if self.show_advanced_sender {
                        "收起手动文件发送"
                    } else {
                        "高级工具 · 手动发送单个文件"
                    })
                    .text()
                    .small()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_advanced_sender = !this.show_advanced_sender;
                        cx.notify();
                    })),
            );
        if self.show_advanced_sender {
            let mut targets = div().h_flex().gap_2().flex_wrap();
            for session in &self.sessions {
                let id = session.session_id.clone();
                targets = targets.child(
                    Button::new(format!("target-{id}"))
                        .label(session.device_name.clone())
                        .secondary()
                        .small()
                        .toggled(self.selected_session_id.as_deref() == Some(id.as_str()))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.selected_session_id = Some(id.clone());
                            cx.notify();
                        })),
                );
            }
            if self.sessions.is_empty() {
                targets = targets.child(
                    Label::new("请先连接接收设备")
                        .text_color(colors.muted)
                        .text_sm(),
                );
            }
            let preview = match &self.file_preview_state {
                Some(Ok((name, size))) => format!("{name} · {}", format_bytes(*size)),
                Some(Err(message)) => message.clone(),
                None => "支持普通文件，复制文件后跨设备粘贴也可以完成传输".into(),
            };
            let file_path = self.file_path.clone();
            page = page.child(
                panel(
                    "手动文件发送",
                    "请明确选择接收设备。路径与发送操作仅用于此工具。",
                    colors,
                )
                .child(Label::new("接收设备").text_xs().text_color(colors.muted))
                .child(targets)
                .child(
                    div()
                        .h_flex()
                        .gap_2()
                        .child(Input::new(&self.file_path).flex_1().min_w(px(0.)))
                        .child(
                            Button::new("choose-file")
                                .label("选择文件")
                                .secondary()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.choose_file(window, cx);
                                })),
                        ),
                )
                .child(Label::new(preview).text_sm().text_color(colors.muted))
                .child(
                    Button::new("send-file")
                        .label("发送到所选设备")
                        .primary()
                        .disabled(
                            self.loading
                                || !self.daemon_online
                                || selected_session(
                                    &self.sessions,
                                    self.selected_session_id.as_deref(),
                                )
                                .is_none()
                                || !matches!(self.file_preview_state, Some(Ok(_))),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let path = file_path.read(cx).value().to_string();
                            this.send_file(path, cx);
                            cx.notify();
                        })),
                ),
            );
        }
        page.into_any_element()
    }

    fn transfers_panel(
        &self,
        colors: &UiColors,
        cx: &mut Context<Self>,
    ) -> gpui_kit::gpui::Stateful<gpui_kit::gpui::Div> {
        let mut transfers = panel(
            "传输记录",
            "显示进行中的传输与最近 15 条记录。内容准备完成后可粘贴，失败时可从远端预览重新请求。",
            colors,
        );
        if self.transfers.is_empty() {
            return transfers.child(
                Label::new("暂无传输记录")
                    .text_sm()
                    .text_color(colors.muted),
            );
        }
        for transfer in self
            .transfers
            .iter()
            .filter(|transfer| active_transfer(&transfer.state))
            .chain(
                self.transfers
                    .iter()
                    .filter(|transfer| !active_transfer(&transfer.state))
                    .take(15),
            )
        {
            let state = match transfer.state {
                TransferState::Queued => "等待传输",
                TransferState::Transferring => "传输中",
                TransferState::Preparing => "正在准备粘贴",
                TransferState::Ready => "可粘贴",
                TransferState::Completed => "已完成",
                TransferState::Cancelled => "已取消",
                TransferState::Failed => "失败",
            };
            let direction = match transfer.direction {
                TransferDirection::Incoming => "来自",
                TransferDirection::Outgoing => "发送到",
            };
            let progress = if transfer.total_bytes == 0 {
                state.to_owned()
            } else {
                format!(
                    "{} / {} · {state}",
                    format_bytes(transfer.completed_bytes),
                    format_bytes(transfer.total_bytes)
                )
            };
            let ratio = if transfer.total_bytes == 0 {
                0.
            } else {
                (transfer.completed_bytes as f64 / transfer.total_bytes as f64).clamp(0., 1.) as f32
            };
            let mut row = div()
                .id(format!(
                    "transfer-{}-{}-{:?}",
                    transfer.session_id, transfer.transfer_id, transfer.direction
                ))
                .v_flex()
                .gap_2()
                .p_3()
                .rounded(px(10.))
                .bg(colors.background)
                .child(
                    div()
                        .h_flex()
                        .justify_between()
                        .gap_3()
                        .child(
                            Label::new(transfer.name.clone())
                                .text_sm()
                                .flex_1()
                                .min_w(px(0.)),
                        )
                        .child(Label::new(state).text_xs().text_color(
                            if transfer.state == TransferState::Failed {
                                colors.danger
                            } else {
                                colors.muted
                            },
                        )),
                )
                .child(
                    Label::new(format!("{direction} {} · {progress}", transfer.device_name))
                        .text_xs()
                        .text_color(colors.muted),
                );
            if matches!(
                transfer.state,
                TransferState::Transferring | TransferState::Preparing | TransferState::Queued
            ) {
                row = row.child(
                    div()
                        .w_full()
                        .h(px(4.))
                        .rounded_full()
                        .bg(colors.border)
                        .child(
                            div()
                                .w(gpui_kit::relative(ratio))
                                .h_full()
                                .rounded_full()
                                .bg(colors.primary),
                        ),
                );
            }
            if let Some(error) = &transfer.error {
                row = row.child(
                    Label::new(error.clone())
                        .text_sm()
                        .text_color(colors.danger),
                );
            }
            if matches!(
                transfer.state,
                TransferState::Queued | TransferState::Transferring | TransferState::Preparing
            ) {
                let cancel = transfer.clone();
                row = row.child(
                    Button::new(format!(
                        "cancel-{}-{:?}",
                        transfer.transfer_id, transfer.direction
                    ))
                    .label("取消传输")
                    .text()
                    .small()
                    .disabled(self.loading || !self.daemon_online)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.cancel_transfer(cancel.clone(), cx);
                        cx.notify();
                    })),
                );
            }
            transfers = transfers.child(row);
        }
        transfers
    }

    fn settings_page(&self, colors: &UiColors, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let identity = panel(
            "本机身份",
            "设备 ID 保持稳定，供配对核对与问题排查使用",
            colors,
        )
        .child(info_row("设备名称", self.device_name.clone(), colors))
        .child(info_row("设备 ID", self.device_id.clone(), colors))
        .child(info_row(
            "接收文件目录",
            self.transfer_directory.clone(),
            colors,
        ));
        let mut service = panel("后台服务", self.daemon_status.clone(), colors);
        if let Some(runtime) = &self.runtime {
            service = service
                .child(
                    div()
                        .v_flex()
                        .gap_4()
                        .child(
                            div()
                                .h_flex()
                                .gap_5()
                                .child(info_row("版本", runtime.version.clone(), colors).flex_1())
                                .child(
                                    info_row("运行平台", runtime.platform.clone(), colors).flex_1(),
                                ),
                        )
                        .child(
                            div()
                                .h_flex()
                                .gap_5()
                                .child(
                                    info_row("配对端口", runtime.pairing_port.to_string(), colors)
                                        .flex_1(),
                                )
                                .child(
                                    info_row("会话端口", runtime.session_port.to_string(), colors)
                                        .flex_1(),
                                ),
                        ),
                )
                .child(info_row("日志目录", runtime.log_directory.clone(), colors));
        } else {
            service = service.child(
                Label::new("运行信息暂不可用，连接后台服务后重试")
                    .text_sm()
                    .text_color(colors.muted),
            );
        }
        service = service.child(
            Button::new("settings-start-service")
                .label(if self.daemon_online {
                    "重新检查服务"
                } else {
                    "启动后台服务"
                })
                .secondary()
                .disabled(self.loading)
                .on_click(cx.listener(|this, _, _, cx| {
                    this.notice = "正在检查并启动后台服务…".into();
                    this.refresh_snapshot(cx, Some("后台服务状态已更新".into()), true);
                    cx.notify();
                })),
        );
        let mut permissions = panel(
            "系统输入与粘贴",
            "以下状态来自后台服务的实际初始化结果",
            colors,
        );
        if let Some(runtime) = &self.runtime {
            for (title, status) in [
                ("键鼠控制", &runtime.input_capture),
                ("粘贴快捷键捕获", &runtime.paste_capture),
            ] {
                permissions = permissions.child(
                    div()
                        .id(format!("capability-{title}"))
                        .v_flex()
                        .gap_2()
                        .p_3()
                        .rounded(px(10.))
                        .bg(colors.background)
                        .child(
                            div()
                                .h_flex()
                                .items_center()
                                .justify_between()
                                .child(Label::new(title))
                                .child(
                                    Label::new(if status.ready {
                                        "已就绪"
                                    } else {
                                        "需要处理"
                                    })
                                    .text_sm()
                                    .text_color(
                                        if status.ready {
                                            colors.success
                                        } else {
                                            colors.warning
                                        },
                                    ),
                                ),
                        )
                        .child(
                            Label::new(status.message.clone())
                                .text_sm()
                                .text_color(colors.muted),
                        ),
                );
            }
        } else {
            permissions = permissions.child(
                Label::new("尚未获得权限状态")
                    .text_sm()
                    .text_color(colors.muted),
            );
        }
        let help = if cfg!(target_os = "macos") {
            "在“系统设置 → 隐私与安全性”中允许 FreeSync 的辅助功能与输入监控。如修改了权限，请退出并重新启动 FreeSync 后检查。两端均需允许输入控制。"
        } else if cfg!(target_os = "windows") {
            "请允许 FreeSync 通过专用网络防火墙。控制以管理员权限运行的应用时，FreeSync 也需要相应权限。两端需在同一可互通网络。"
        } else {
            "请确认图形桌面允许输入捕获与注入，并允许设备发现与会话端口通过防火墙。"
        };
        div().v_flex().gap_5().child(identity).child(service).child(permissions)
            .child(panel("恢复与排查", help, colors)
                .child(Label::new(format!("搜不到设备时，使用 IP 地址手动添加，并核对两端显示的端口。配对比较码不一致时拒绝请求。连接中断后可在设备页重新连接。按 {} 收回键鼠控制。", release_control_shortcut(cfg!(target_os = "macos")))).text_sm().text_color(colors.muted)))
            .into_any_element()
    }
}

impl Render for FreeSyncWindow {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = UiColors::from_theme(cx.theme());
        let file_path_value = self.file_path.read(cx).value().to_string();
        self.sync_file_preview(file_path_value.trim(), cx);
        let mut menu = SidebarMenu::new();
        for page in Page::ALL {
            let icon = match page {
                Page::Overview => IconName::LayoutDashboard,
                Page::Devices => IconName::Network,
                Page::Layout => IconName::Frame,
                Page::Clipboard => IconName::Copy,
                Page::Settings => IconName::Settings,
            };
            menu = menu.child(
                SidebarMenuItem::new(page.title())
                    .id(format!("nav-{page:?}"))
                    .icon(icon)
                    .active(self.active_nav == page)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.active_nav = page;
                        this.confirm_revoke = None;
                        cx.notify();
                    })),
            );
        }
        let sidebar = Sidebar::new("main-sidebar")
            .collapsible(false)
            .w(px(216.))
            .header(
                SidebarHeader::new().child(
                    div()
                        .h_flex()
                        .items_center()
                        .gap_3()
                        .py_3()
                        .child(
                            img(self.logo_path.clone())
                                .size(px(38.))
                                .object_fit(ObjectFit::Contain),
                        )
                        .child(
                            div()
                                .v_flex()
                                .gap_1()
                                .child(
                                    Label::new("FreeSync")
                                        .font_weight(gpui_kit::FontWeight::SEMIBOLD),
                                )
                                .child(
                                    Label::new("跨设备，自然衔接")
                                        .text_xs()
                                        .text_color(colors.muted),
                                ),
                        ),
                ),
            )
            .child(SidebarGroup::new("工作空间").child(menu))
            .footer(
                SidebarFooter::new().child(
                    div()
                        .v_flex()
                        .gap_3()
                        .p_2()
                        .child(
                            div()
                                .h_flex()
                                .items_center()
                                .gap_2()
                                .child(div().size(px(7.)).rounded_full().bg(
                                    if self.daemon_online {
                                        colors.success
                                    } else {
                                        colors.warning
                                    },
                                ))
                                .child(
                                    Label::new(if self.loading {
                                        "正在同步…"
                                    } else if self.daemon_online {
                                        "后台服务在线"
                                    } else {
                                        "后台服务离线"
                                    })
                                    .text_xs(),
                                ),
                        )
                        .child(Label::new(self.device_name.clone()).text_sm())
                        .child(
                            Label::new(format!("{} 台设备已连接", self.sessions.len()))
                                .text_xs()
                                .text_color(colors.muted),
                        ),
                ),
            );
        let main_stage = match self.active_nav {
            Page::Overview => self.overview_page(&colors, cx),
            Page::Devices => self.devices_page(&colors, cx),
            Page::Layout => self.layout_page(&colors, cx),
            Page::Clipboard => self.clipboard_page(&colors, cx),
            Page::Settings => self.settings_page(&colors, cx),
        };
        let mut content = div()
            .id(format!("page-{:?}", self.active_nav))
            .flex_1()
            .min_w(px(0.))
            .min_h(px(0.))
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
                    .flex_shrink_0()
                    .flex_wrap()
                    .gap_4()
                    .child(
                        div()
                            .v_flex()
                            .flex_1()
                            .min_w(px(280.))
                            .gap_2()
                            .child(
                                Label::new(self.active_nav.title())
                                    .text_lg()
                                    .font_weight(gpui_kit::FontWeight::SEMIBOLD),
                            )
                            .child(
                                Label::new(self.active_nav.description())
                                    .text_sm()
                                    .text_color(colors.muted),
                            ),
                    )
                    .child(
                        div()
                            .h_flex()
                            .flex_shrink_0()
                            .gap_2()
                            .items_center()
                            .child(
                                Button::new("toggle-sharing")
                                    .label(
                                        if self
                                            .runtime
                                            .as_ref()
                                            .is_some_and(|runtime| runtime.sharing_paused)
                                        {
                                            "恢复共享"
                                        } else {
                                            "暂停共享"
                                        },
                                    )
                                    .secondary()
                                    .small()
                                    .disabled(
                                        self.loading
                                            || !self.daemon_online
                                            || self.runtime.is_none(),
                                    )
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(runtime) = &this.runtime {
                                            this.set_sharing_paused(!runtime.sharing_paused, cx);
                                            cx.notify();
                                        }
                                    })),
                            )
                            .child(
                                Button::new("refresh")
                                    .icon(IconName::RefreshCw)
                                    .label("刷新")
                                    .secondary()
                                    .small()
                                    .loading(self.loading)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.refresh_async(cx, Some("状态已刷新".into()));
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        if self
            .runtime
            .as_ref()
            .is_some_and(|runtime| runtime.sharing_paused)
        {
            content = content.child(panel("跨设备共享已暂停", "键鼠控制、剪贴板与文件共享已暂停，已配对设备与屏幕布局会保留。点击右上方“恢复共享”继续使用。", &colors));
        }
        if !self.daemon_online {
            content = content.child(
                panel(
                    if self.loading {
                        "正在连接后台服务"
                    } else {
                        "后台服务未连接"
                    },
                    "设备发现、剪贴板与键鼠协同需要后台服务保持运行。启动后会自动恢复状态。",
                    &colors,
                )
                .child(
                    Button::new("recover-daemon")
                        .label("启动后台服务")
                        .primary()
                        .disabled(self.loading)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.notice = "正在启动后台服务…".into();
                            this.refresh_snapshot(cx, Some("后台服务状态已更新".into()), true);
                            cx.notify();
                        })),
                ),
            );
        }
        if let Some(error) = &self.error {
            content = content.child(
                Alert::error("state-error", error.clone())
                    .title("状态读取遇到问题")
                    .small(),
            );
        }
        if let Some(error) = &self.watch_error {
            content = content.child(
                Alert::error("watch-error", error.clone())
                    .title("无法读取部分后台状态")
                    .small(),
            );
        }
        if !self.notice.is_empty() {
            content = content.child(
                div()
                    .h_flex()
                    .items_center()
                    .gap_3()
                    .p_3()
                    .rounded(px(10.))
                    .bg(colors.panel)
                    .border_1()
                    .border_color(if self.notice_error {
                        colors.danger
                    } else {
                        colors.border
                    })
                    .child(
                        Label::new(self.notice.clone())
                            .min_w(px(0.))
                            .text_sm()
                            .text_color(if self.notice_error {
                                colors.danger
                            } else {
                                colors.foreground
                            })
                            .flex_1(),
                    )
                    .child(
                        Button::new("dismiss-notice")
                            .label("知道了")
                            .text()
                            .small()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.notice.clear();
                                cx.notify();
                            })),
                    ),
            );
        }
        if !self.pending_pairings.is_empty() && self.active_nav != Page::Devices {
            content = content.child(
                div()
                    .h_flex()
                    .justify_between()
                    .items_center()
                    .gap_3()
                    .p_3()
                    .rounded(px(10.))
                    .border_1()
                    .border_color(colors.warning)
                    .child(
                        Label::new(format!(
                            "有 {} 个配对请求需要核对比较码",
                            self.pending_pairings.len()
                        ))
                        .text_sm(),
                    )
                    .child(self.navigate_button(
                        "review-pairings",
                        "查看并确认",
                        Page::Devices,
                        cx,
                    )),
            );
        }
        div()
            .size_full()
            .h_flex()
            .bg(colors.background)
            .text_color(colors.foreground)
            .child(sidebar)
            .child(
                content.child(
                    div()
                        .w_full()
                        .min_w(px(0.))
                        .flex_shrink_0()
                        .child(main_stage),
                ),
            )
    }
}
