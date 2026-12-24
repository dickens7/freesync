use super::*;
use freesync_protocol::{InputCoordinateSpace, LayoutDevice};
use std::sync::{atomic::Ordering, mpsc::TryRecvError};

// Count movement samples only. Diagnostics never retain keys, buttons or cursor positions.
struct MotionDiagnostics {
    reported_at: Instant,
    samples: u64,
    moving: u64,
}

impl Default for MotionDiagnostics {
    fn default() -> Self {
        Self {
            reported_at: Instant::now(),
            samples: 0,
            moving: 0,
        }
    }
}

impl MotionDiagnostics {
    fn sample(&mut self, moving: bool, side: &'static str) {
        self.samples += 1;
        self.moving += u64::from(moving);
        if self.reported_at.elapsed() >= Duration::from_secs(1) {
            tracing::debug!(
                side,
                samples = self.samples,
                moving = self.moving,
                "handoff motion samples"
            );
            self.reported_at = Instant::now();
            self.samples = 0;
            self.moving = 0;
        }
    }
}

/// Remember releases, not keystroke history. Auto-repeat produces a single release.
#[derive(Default)]
struct Held(Vec<InputMessage>);

impl Held {
    fn observe(&mut self, event: &InputMessage) {
        let (release, down) = match event {
            InputMessage::Key { key, pressed } => (
                InputMessage::Key {
                    key: key.clone(),
                    pressed: false,
                },
                *pressed,
            ),
            InputMessage::MouseButton { button, pressed } => (
                InputMessage::MouseButton {
                    button: button.clone(),
                    pressed: false,
                },
                *pressed,
            ),
            InputMessage::MouseMove { .. } | InputMessage::Scroll { .. } => return,
        };
        self.0.retain(|existing| existing != &release);
        if down {
            self.0.push(release);
        }
    }
}

/// A session owns its injected keys. Dropping it also covers cancellation of
/// the session task and a transport failure before the sender could let go.
pub(super) struct Injected<'a> {
    core: &'a FreeSyncCore,
    held: Held,
    consuming_v: bool,
    motion: MotionDiagnostics,
}

impl<'a> Injected<'a> {
    pub(super) fn new(core: &'a FreeSyncCore) -> Self {
        Self {
            core,
            held: Held::default(),
            consuming_v: false,
            motion: MotionDiagnostics::default(),
        }
    }

    pub(super) fn receive(
        &mut self,
        frame: SessionFrame,
        offers: &FileOfferStore,
        session_id: &str,
    ) -> Result<Option<ClipboardOfferInfo>, String> {
        let Ok(BusinessMessage::Input(message)) = serde_json::from_slice(&frame.payload) else {
            return Err("invalid input frame".into());
        };
        if frame.message_type != 1 {
            return Err("unsupported input message".into());
        }
        // A remote shortcut belongs to the authenticated sender. Resolving it
        // through a global OS hook would lose the session identity.
        if let InputMessage::Key { key, pressed } = &message
            && key.eq_ignore_ascii_case("v")
        {
            if self.consuming_v {
                self.consuming_v = *pressed;
                return Ok(None);
            }
            let held_key = |name: &str| {
                self.held.0.iter().any(|input|matches!(input,InputMessage::Key{key,..} if key.eq_ignore_ascii_case(name)))
            };
            if *pressed && held_key("Control") && !held_key("Alt") && !held_key("Shift") {
                let remote = offers.remote();
                if let Some(offer) = remote
                    .shortcut_offer()
                    .filter(|o| o.session_id == session_id)
                    .cloned()
                {
                    self.consuming_v = true;
                    return Ok(Some(offer));
                }
            }
        }
        let event = match &message {
            InputMessage::MouseMove {
                x,
                y,
                coordinate_space: Some(space),
            } => InputEvent::MouseMove(map_handoff_cursor(
                (*x, *y),
                *space,
                self.core.screen_bounds().map_err(|e| e.to_string())?,
            )?),
            _ => map_input_message(message.clone())?,
        };
        self.core.inject_input(event).map_err(|e| e.to_string())?;
        if matches!(message, InputMessage::MouseMove { .. }) {
            self.motion.sample(true, "receiver");
        }
        self.held.observe(&message);
        Ok(None)
    }
}

fn map_remote_cursor(
    cursor: (i32, i32),
    space: InputCoordinateSpace,
    bounds: (i32, i32, u32, u32),
) -> Result<MouseMoveEvent, String> {
    let (sx, sy, width, height) = bounds;
    if !(16..=65_536).contains(&space.width)
        || !(16..=65_536).contains(&space.height)
        || width == 0
        || height == 0
        || i64::from(sx) + i64::from(width) - 1 > i64::from(i32::MAX)
        || i64::from(sy) + i64::from(height) - 1 > i64::from(i32::MAX)
    {
        return Err("input coordinate space is invalid".into());
    }
    let map = |value: i32, logical: u32, origin: i32, native: u32| {
        let offset = i64::from(value).clamp(0, i64::from(logical) - 1);
        // Preserve both endpoints and native origin, including displays whose
        // native coordinate unit is a point instead of a physical pixel.
        (i64::from(origin) + offset * (i64::from(native) - 1) / (i64::from(logical) - 1)) as i32
    };
    Ok(MouseMoveEvent {
        x: map(cursor.0, space.width, sx, width),
        y: map(cursor.1, space.height, sy, height),
    })
}

fn map_handoff_cursor(
    cursor: (i32, i32),
    space: InputCoordinateSpace,
    bounds: (i32, i32, u32, u32),
) -> Result<MouseMoveEvent, String> {
    let mapped = map_remote_cursor(cursor, space, bounds)?;
    let interior = |value: i32, origin: i32, extent: u32| {
        let first = i64::from(origin);
        let last = first + i64::from(extent) - 1;
        let inset = 3.min((last - first) / 2);
        i64::from(value).clamp(first + inset, last - inset) as i32
    };
    // Layout pixels can shrink below the receiver's edge trigger after scaling.
    // Keep the guard in native coordinates so only the source decides when the
    // handoff returns. Tiny displays retain the largest symmetric interior.
    Ok(MouseMoveEvent {
        x: interior(mapped.x, bounds.0, bounds.2),
        y: interior(mapped.y, bounds.1, bounds.3),
    })
}

impl Drop for Injected<'_> {
    fn drop(&mut self) {
        for release in self.held.0.drain(..).rev() {
            if let Ok(event) = map_input_message(release) {
                let _ = self.core.inject_input(event);
            }
        }
    }
}

fn outbound(event: InputEvent) -> InputMessage {
    match event {
        InputEvent::Key(KeyEvent { key, pressed }) => InputMessage::Key { key, pressed },
        InputEvent::MouseButton(MouseButtonEvent { button, pressed }) => {
            InputMessage::MouseButton {
                pressed,
                button: match button {
                    MouseButton::Left => MouseButtonMessage::Left,
                    MouseButton::Right => MouseButtonMessage::Right,
                    MouseButton::Middle => MouseButtonMessage::Middle,
                    MouseButton::Other(n) => MouseButtonMessage::Other(n),
                },
            }
        }
        InputEvent::MouseMove(MouseMoveEvent { x, y }) => InputMessage::MouseMove {
            x,
            y,
            coordinate_space: None,
        },
        InputEvent::Scroll(event) => InputMessage::Scroll {
            delta_x: event.delta_x,
            delta_y: event.delta_y,
            unit: match event.unit {
                freesync_platform::ScrollUnit::Wheel => freesync_protocol::ScrollUnit::Wheel,
                freesync_platform::ScrollUnit::Pixels => freesync_protocol::ScrollUnit::Pixels,
            },
        },
    }
}

struct Active {
    source: LayoutDevice,
    target: LayoutDevice,
    sender: mpsc::Sender<SessionCommand>,
    direction: EdgeDirection,
    held: Held,
    anchor: (i32, i32),
    remote: (i32, i32),
    motion_remainder: (i64, i64),
    context: u64,
    bounds: (i32, i32, u32, u32),
    motion: MotionDiagnostics,
}

fn step_axis(direction: EdgeDirection, prev: i32, delta: i32, extent: i32) -> Option<i32> {
    let value = prev.saturating_add(delta).clamp(0, extent - 1);
    match direction {
        EdgeDirection::Right | EdgeDirection::Down if value == 0 => None,
        EdgeDirection::Left | EdgeDirection::Up if value == extent - 1 => None,
        _ => Some(value),
    }
}

impl Active {
    fn send(&mut self, message: InputMessage) -> bool {
        let Ok(permit) = self.sender.try_reserve() else {
            warn!("handoff input queue unavailable; returning control");
            return false;
        };
        self.held.observe(&message);
        permit.send(SessionCommand::Input(message));
        true
    }

    fn advance(&mut self, core: &FreeSyncCore, cursor: (i32, i32)) -> bool {
        let raw_dx = cursor.0.saturating_sub(self.anchor.0);
        let raw_dy = cursor.1.saturating_sub(self.anchor.1);
        self.motion.sample((raw_dx, raw_dy) != (0, 0), "source");
        if (raw_dx, raw_dy) == (0, 0) {
            return true;
        }
        let dx = scaled_motion(
            raw_dx,
            self.source.width,
            self.bounds.2,
            &mut self.motion_remainder.0,
        );
        let dy = scaled_motion(
            raw_dy,
            self.source.height,
            self.bounds.3,
            &mut self.motion_remainder.1,
        );
        let (w, h) = (self.target.width as i32, self.target.height as i32);
        let (x, y) = match self.direction {
            EdgeDirection::Left | EdgeDirection::Right => {
                let Some(x) = step_axis(self.direction, self.remote.0, dx, w) else {
                    info!("handoff return boundary reached");
                    return false;
                };
                (x, self.remote.1.saturating_add(dy).clamp(0, h - 1))
            }
            EdgeDirection::Up | EdgeDirection::Down => {
                let Some(y) = step_axis(self.direction, self.remote.1, dy, h) else {
                    info!("handoff return boundary reached");
                    return false;
                };
                (self.remote.0.saturating_add(dx).clamp(0, w - 1), y)
            }
        };
        // Only guard the injected pixel. Logical motion must accumulate even
        // when the user moves back across the guard a single pixel at a time.
        self.remote = (x, y);
        if !self.send(InputMessage::MouseMove {
            x: x.clamp(3, w - 4),
            y: y.clamp(3, h - 4),
            coordinate_space: Some(InputCoordinateSpace {
                width: self.target.width,
                height: self.target.height,
            }),
        }) {
            return false;
        }
        if let Err(error) = core.warp_cursor(self.anchor.0, self.anchor.1) {
            warn!(%error, "handoff cursor recenter failed");
            return false;
        }
        true
    }

    fn return_cursor(&self, bounds: (i32, i32, u32, u32)) -> (i32, i32) {
        let (sx, sy, width, height) = bounds;
        let map = |value: i64, origin: i32, logical: u32, physical_origin: i32, physical: u32| {
            let offset = (value - i64::from(origin)).clamp(0, i64::from(logical) - 1);
            let pixel = offset * i64::from(physical) / i64::from(logical);
            physical_origin.saturating_add(pixel as i32)
        };
        match self.direction {
            EdgeDirection::Left | EdgeDirection::Right => (
                local_edge_anchor(sx, width, self.direction),
                map(
                    i64::from(self.target.y) + i64::from(self.remote.1),
                    self.source.y,
                    self.source.height,
                    sy,
                    height,
                ),
            ),
            EdgeDirection::Up | EdgeDirection::Down => (
                map(
                    i64::from(self.target.x) + i64::from(self.remote.0),
                    self.source.x,
                    self.source.width,
                    sx,
                    width,
                ),
                local_edge_anchor(sy, height, self.direction),
            ),
        }
    }

    async fn finish(self) {
        for release in self.held.0.into_iter().rev() {
            if self
                .sender
                .send(SessionCommand::Input(release))
                .await
                .is_err()
            {
                break;
            }
        }
    }
}

fn scaled_motion(delta: i32, logical: u32, native: u32, remainder: &mut i64) -> i32 {
    let numerator = i64::from(delta) * i64::from(logical) + *remainder;
    let denominator = i64::from(native.max(1));
    *remainder = numerator % denominator;
    (numerator / denominator).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

fn select_target<'a>(
    layout: &'a ScreenLayout,
    local_id: &str,
    bounds: (i32, i32, u32, u32),
    cursor: (i32, i32),
) -> Option<(EdgeDirection, &'a LayoutDevice, (i32, i32))> {
    let (sx, sy, width, height) = bounds;
    let local = layout.devices.iter().find(|d| d.device_id == local_id)?;
    if !local.enabled
        || width < 20
        || height < 20
        || width > i32::MAX as u32
        || height > i32::MAX as u32
        || !(16..=65_536).contains(&local.width)
        || !(16..=65_536).contains(&local.height)
        || !(0..i64::from(width)).contains(&(i64::from(cursor.0) - i64::from(sx)))
        || !(0..i64::from(height)).contains(&(i64::from(cursor.1) - i64::from(sy)))
    {
        return None;
    }
    let x = i64::from(local.x)
        + (i64::from(cursor.0) - i64::from(sx)) * i64::from(local.width) / i64::from(width);
    let y = i64::from(local.y)
        + (i64::from(cursor.1) - i64::from(sy)) * i64::from(local.height) / i64::from(height);
    let edges = [
        (
            EdgeDirection::Right,
            cursor.0 >= sx.saturating_add(width as i32 - 2),
        ),
        (EdgeDirection::Left, cursor.0 <= sx.saturating_add(1)),
        (
            EdgeDirection::Down,
            cursor.1 >= sy.saturating_add(height as i32 - 2),
        ),
        (EdgeDirection::Up, cursor.1 <= sy.saturating_add(1)),
    ];
    let mut selected = None;
    for (direction, at_edge) in edges {
        if !at_edge {
            continue;
        }
        for device in layout.devices.iter().filter(|d| {
            d.enabled
                && d.device_id != local_id
                && (16..=65_536).contains(&d.width)
                && (16..=65_536).contains(&d.height)
        }) {
            let entry = match direction {
                EdgeDirection::Right | EdgeDirection::Left => {
                    let aligned = match direction {
                        EdgeDirection::Right => {
                            i64::from(device.x) == i64::from(local.x) + i64::from(local.width)
                        }
                        _ => i64::from(device.x) + i64::from(device.width) == i64::from(local.x),
                    };
                    if !aligned
                        || !(i64::from(device.y)..i64::from(device.y) + i64::from(device.height))
                            .contains(&y)
                    {
                        continue;
                    }
                    (
                        if matches!(direction, EdgeDirection::Right) {
                            8
                        } else {
                            device.width as i32 - 8
                        },
                        (y - i64::from(device.y)) as i32,
                    )
                }
                EdgeDirection::Down | EdgeDirection::Up => {
                    let aligned = match direction {
                        EdgeDirection::Down => {
                            i64::from(device.y) == i64::from(local.y) + i64::from(local.height)
                        }
                        _ => i64::from(device.y) + i64::from(device.height) == i64::from(local.y),
                    };
                    if !aligned
                        || !(i64::from(device.x)..i64::from(device.x) + i64::from(device.width))
                            .contains(&x)
                    {
                        continue;
                    }
                    (
                        (x - i64::from(device.x)) as i32,
                        if matches!(direction, EdgeDirection::Down) {
                            8
                        } else {
                            device.height as i32 - 8
                        },
                    )
                }
            };
            // A corner or overlapping edge must not choose a peer arbitrarily.
            if selected.is_some() {
                return None;
            }
            selected = Some((direction, device, entry));
        }
    }
    selected
}

impl SessionRegistry {
    fn input_sender(&self, device: &str) -> Option<mpsc::Sender<SessionCommand>> {
        let all = self
            .sessions
            .lock()
            .expect("session registry mutex poisoned");
        let mut matching = all.values().filter(|entry| entry.info.device_id == device);
        let first = matching.next()?;
        if matching.next().is_some() {
            return None;
        }
        Some(first.commands.clone())
    }
}

pub(super) async fn run_edge_switcher(
    core: Arc<FreeSyncCore>,
    sessions: Arc<SessionRegistry>,
    layout: Arc<Mutex<ScreenLayout>>,
    local_device_id: String,
) {
    let mut ticker = tokio::time::interval(Duration::from_millis(16));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut listener = None;
    let mut active: Option<Active> = None;
    let mut needs_interior = false;
    let mut last: Option<Instant> = None;
    let mut last_start_warning: Option<Instant> = None;
    loop {
        ticker.tick().await;
        let screen = layout.lock().expect("screen layout mutex poisoned").clone();
        if active.is_none()
            && !screen.devices.iter().any(|d| {
                d.enabled
                    && d.device_id != local_device_id
                    && sessions.input_sender(&d.device_id).is_some()
            })
        {
            listener = None;
            core.set_input_capture_status(
                false,
                if sessions.is_paused() {
                    "共享已暂停，恢复后自动启用键鼠监听"
                } else {
                    "连接设备并保存布局后启用键鼠监听"
                },
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        }
        if listener.is_none() {
            match core.start_handoff_listener() {
                Ok(pair) => {
                    core.set_input_capture_status(true, "键鼠监听已就绪");
                    listener = Some(pair);
                }
                Err(error) => {
                    core.set_input_capture_status(false, format!("键鼠监听不可用 · {error}"));
                    warn!(%error,"edge handoff input listener unavailable");
                    tokio::time::sleep(Duration::from_secs(3)).await;
                    continue;
                }
            }
        }
        let (events, enabled) = listener.as_ref().expect("listener initialized");
        let geometry = core
            .screen_bounds()
            .and_then(|bounds| core.cursor_position().map(|pos| (bounds, pos)));
        if let Some(current) = active.as_mut() {
            let listener_enabled = enabled.load(Ordering::Acquire);
            let geometry_matches = geometry
                .as_ref()
                .is_ok_and(|(bounds, _)| *bounds == current.bounds);
            // Preserve fail-open short-circuiting. Querying the Windows helper
            // after capture or geometry fails could delay remote key releases.
            let context_matches = (listener_enabled && geometry_matches).then(|| {
                core.platform().input.handoff_context().ok().flatten() == Some(current.context)
            });
            let same_desktop = context_matches == Some(true);
            let layout_matches = screen.devices.contains(&current.target)
                && screen.devices.contains(&current.source);
            let session_matches = sessions
                .input_sender(&current.target.device_id)
                .is_some_and(|sender| sender.same_channel(&current.sender));
            let mut keep = same_desktop
                && layout_matches
                && session_matches
                && geometry
                    .as_ref()
                    .is_ok_and(|(_, cursor)| current.advance(&core, *cursor));
            let mut listener_disconnected = false;
            while keep {
                match events.try_recv() {
                    Ok(event) => keep = current.send(outbound(event)),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        core.set_input_capture_status(false, "键鼠监听已断开，正在重新启动");
                        listener_disconnected = true;
                        keep = false;
                    }
                }
            }
            if !keep {
                info!(
                    peer = %current.target.device_id,
                    listener_enabled, geometry_matches, ?context_matches,
                    layout_matches, session_matches, listener_disconnected,
                    "edge handoff ended"
                );
                enabled.store(false, Ordering::Release);
                let previous = active.take().expect("active handoff");
                needs_interior = !same_desktop;
                if same_desktop && let Ok((bounds, _)) = geometry {
                    let (x, y) = previous.return_cursor(bounds);
                    let _ = core.warp_cursor(x, y);
                }
                previous.finish().await;
                if listener_disconnected {
                    listener = None;
                }
                last = Some(Instant::now());
            }
            continue;
        }
        if last.is_some_and(|when| when.elapsed() < Duration::from_millis(250)) {
            continue;
        }
        let Ok((bounds, cursor)) = geometry else {
            continue;
        };
        if needs_interior {
            let x = cursor.0.saturating_sub(bounds.0);
            let y = cursor.1.saturating_sub(bounds.1);
            needs_interior =
                !(8..bounds.2 as i32 - 7).contains(&x) || !(8..bounds.3 as i32 - 7).contains(&y);
            continue;
        }
        let Some((direction, target, (x, y))) =
            select_target(&screen, &local_device_id, bounds, cursor)
        else {
            continue;
        };
        let Some(sender) = sessions.input_sender(&target.device_id) else {
            continue;
        };
        let Ok(Some(context)) = core.platform().input.handoff_context() else {
            needs_interior = true;
            continue;
        };
        if !core.platform().input.can_start_handoff() {
            needs_interior = true;
            continue;
        }
        // A previous handoff must never leave events for the next peer.
        while events.try_recv().is_ok() {}
        if matches!(events.try_recv(), Err(TryRecvError::Disconnected)) {
            core.set_input_capture_status(false, "键鼠监听已断开，正在重新启动");
            listener = None;
            continue;
        }
        let anchor = (
            bounds.0 + bounds.2 as i32 / 2,
            bounds.1 + bounds.3 as i32 / 2,
        );
        if let Err(error) = sender.try_send(SessionCommand::Input(InputMessage::MouseMove {
            x: x.clamp(3, target.width as i32 - 4),
            y: y.clamp(3, target.height as i32 - 4),
            coordinate_space: Some(InputCoordinateSpace {
                width: target.width,
                height: target.height,
            }),
        })) {
            if last_start_warning.is_none_or(|when| when.elapsed() >= Duration::from_secs(3)) {
                warn!(%error, "handoff initial input queue unavailable");
                last_start_warning = Some(Instant::now());
            }
            continue;
        }
        if let Err(error) = core.warp_cursor(anchor.0, anchor.1) {
            if last_start_warning.is_none_or(|when| when.elapsed() >= Duration::from_secs(3)) {
                warn!(%error, "handoff initial cursor recenter failed");
                last_start_warning = Some(Instant::now());
            }
            continue;
        }
        info!(peer = %target.device_id, ?direction,
            native_width = bounds.2, native_height = bounds.3,
            target_width = target.width, target_height = target.height,
            "edge handoff started");
        active = Some(Active {
            source: screen
                .devices
                .iter()
                .find(|d| d.device_id == local_device_id)
                .expect("selected local layout")
                .clone(),
            target: target.clone(),
            sender,
            direction,
            held: Held::default(),
            anchor,
            remote: (x, y),
            motion_remainder: (0, 0),
            context,
            bounds,
            motion: MotionDiagnostics::default(),
        });
        enabled.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DisplayInput {
        bounds: (i32, i32, u32, u32),
        recorded: freesync_platform::MockInputAdapter,
    }

    impl freesync_platform::InputAdapter for DisplayInput {
        fn inject(&self, event: InputEvent) -> freesync_platform::PlatformResult<()> {
            self.recorded.inject(event)
        }
        fn screen_bounds(&self) -> freesync_platform::PlatformResult<(i32, i32, u32, u32)> {
            Ok(self.bounds)
        }
        fn warp_cursor(&self, _x: i32, _y: i32) -> freesync_platform::PlatformResult<()> {
            Ok(())
        }
    }

    #[test]
    fn scroll_round_trips_to_platform_without_becoming_held_input() {
        for unit in [
            freesync_protocol::ScrollUnit::Wheel,
            freesync_protocol::ScrollUnit::Pixels,
        ] {
            let message = InputMessage::Scroll {
                delta_x: -30,
                delta_y: 120,
                unit,
            };
            assert_eq!(
                outbound(map_input_message(message.clone()).unwrap()),
                message
            );
            let mut held = Held::default();
            held.observe(&message);
            assert!(held.0.is_empty());
        }
        assert!(
            map_input_message(InputMessage::Scroll {
                delta_x: i32::MIN,
                delta_y: 0,
                unit: freesync_protocol::ScrollUnit::Wheel
            })
            .is_err()
        );
    }

    #[test]
    fn primary_display_mapping_covers_full_native_extent_and_nonzero_origin() {
        let space = InputCoordinateSpace {
            width: 1920,
            height: 1080,
        };
        for bounds in [
            (0, 0, 2560, 1440),
            (0, 0, 1512, 982),
            (-1512, -400, 1512, 982),
        ] {
            for (cursor, expected) in [
                ((0, 0), (bounds.0, bounds.1)),
                (
                    (1919, 1079),
                    (
                        bounds.0 + bounds.2 as i32 - 1,
                        bounds.1 + bounds.3 as i32 - 1,
                    ),
                ),
                (
                    (i32::MIN, i32::MAX),
                    (bounds.0, bounds.1 + bounds.3 as i32 - 1),
                ),
            ] {
                let event = map_remote_cursor(cursor, space, bounds).unwrap();
                assert_eq!((event.x, event.y), expected);
            }
        }
        assert!(
            map_remote_cursor(
                (1, 1),
                InputCoordinateSpace {
                    width: 0,
                    height: 1080
                },
                (0, 0, 2560, 1440)
            )
            .is_err()
        );
        assert!(map_remote_cursor((1, 1), space, (0, 0, 0, 1440)).is_err());
        assert!(map_remote_cursor((1, 1), space, (i32::MAX, 0, 2560, 1440)).is_err());
    }

    #[test]
    fn scaled_handoff_guard_cannot_start_a_return_handoff_on_the_receiver() {
        let space = InputCoordinateSpace {
            width: 1920,
            height: 1080,
        };
        let local = LayoutDevice {
            device_id: "receiver".into(),
            x: 0,
            y: 0,
            width: space.width,
            height: space.height,
            enabled: true,
        };
        // The old logical guard lands in the native edge trigger on a smaller
        // Windows desktop, before the source's return state reaches zero.
        let raw = map_remote_cursor((3, 540), space, (0, 0, 1008, 623)).unwrap();
        assert_eq!(raw.x, 1);
        for bounds in [
            (0, 0, 1008, 623),
            (0, 0, 1512, 982),
            (0, 0, 2560, 1440),
            (-1512, -400, 1512, 982),
            (500, -300, 1008, 623),
        ] {
            for (peer_x, peer_y, cursor) in [
                (-1920, 0, (3, 540)),
                (1920, 0, (1916, 540)),
                (0, -1080, (960, 3)),
                (0, 1080, (960, 1076)),
            ] {
                let screen = ScreenLayout {
                    devices: vec![
                        local.clone(),
                        LayoutDevice {
                            device_id: "source".into(),
                            x: peer_x,
                            y: peer_y,
                            ..local.clone()
                        },
                    ],
                };
                if bounds.2 == 1008 && peer_x == -1920 {
                    let raw = map_remote_cursor(cursor, space, bounds).unwrap();
                    assert!(select_target(&screen, "receiver", bounds, (raw.x, raw.y)).is_some());
                }
                let mapped = map_handoff_cursor(cursor, space, bounds).unwrap();
                assert!(
                    select_target(&screen, "receiver", bounds, (mapped.x, mapped.y)).is_none(),
                    "receiver must not return control for {cursor:?} on {bounds:?}"
                );
                assert!((bounds.0 + 3..=bounds.0 + bounds.2 as i32 - 4).contains(&mapped.x));
                assert!((bounds.1 + 3..=bounds.1 + bounds.3 as i32 - 4).contains(&mapped.y));
            }
        }
    }

    #[test]
    fn native_handoff_guard_preserves_an_interior_for_tiny_displays() {
        let space = InputCoordinateSpace {
            width: 1920,
            height: 1080,
        };
        for width in 1..=8 {
            for height in 1..=8 {
                let bounds = (-10, 20, width, height);
                let inset_x = 3.min((width as i32 - 1) / 2);
                let inset_y = 3.min((height as i32 - 1) / 2);
                let first = map_handoff_cursor((i32::MIN, i32::MIN), space, bounds).unwrap();
                let last = map_handoff_cursor((i32::MAX, i32::MAX), space, bounds).unwrap();
                assert_eq!((first.x, first.y), (-10 + inset_x, 20 + inset_y));
                assert_eq!(
                    (last.x, last.y),
                    (
                        -10 + width as i32 - 1 - inset_x,
                        20 + height as i32 - 1 - inset_y
                    )
                );
            }
        }
        for bounds in [
            (i32::MIN, i32::MIN, 20, 20),
            (i32::MAX - 19, i32::MAX - 19, 20, 20),
        ] {
            assert!(map_handoff_cursor((0, 0), space, bounds).is_ok());
            assert!(map_handoff_cursor((1919, 1079), space, bounds).is_ok());
        }
        assert!(map_handoff_cursor((0, 0), space, (0, 0, 0, 1)).is_err());
        assert!(map_handoff_cursor((0, 0), space, (0, 0, 1, 0)).is_err());
    }

    #[test]
    fn receiver_scales_declared_layout_units_and_preserves_legacy_native_coordinates() {
        let input = Arc::new(DisplayInput {
            bounds: (-300, 40, 2560, 1440),
            recorded: freesync_platform::MockInputAdapter::default(),
        });
        let core = FreeSyncCore::new(
            PlatformServices {
                input: input.clone(),
                ..PlatformServices::mock()
            },
            String::new(),
        )
        .unwrap();
        let offers = FileOfferStore::new();
        let mut injected = Injected::new(&core);
        for coordinate_space in [
            Some(InputCoordinateSpace {
                width: 1920,
                height: 1080,
            }),
            None,
        ] {
            injected
                .receive(
                    SessionFrame {
                        channel: Channel::Input,
                        message_type: 1,
                        sequence: 1,
                        payload: serde_json::to_vec(&BusinessMessage::Input(
                            InputMessage::MouseMove {
                                x: 1919,
                                y: 1079,
                                coordinate_space,
                            },
                        ))
                        .unwrap(),
                    },
                    &offers,
                    "peer",
                )
                .unwrap();
        }
        assert_eq!(
            input.recorded.events(),
            [
                InputEvent::MouseMove(MouseMoveEvent { x: 2256, y: 1476 }),
                InputEvent::MouseMove(MouseMoveEvent { x: 1919, y: 1079 }),
            ]
        );
    }

    #[test]
    fn fractional_source_motion_accumulates_without_losing_slow_movement() {
        for direction in [-1, 1] {
            let mut remainder = 0;
            let moved: i32 = (0..4)
                .map(|_| scaled_motion(direction, 1920, 2560, &mut remainder))
                .sum();
            assert_eq!(moved, 3 * direction);
            assert_eq!(remainder, 0);
            let moved: i32 = (0..1512)
                .map(|_| scaled_motion(direction, 1920, 1512, &mut remainder))
                .sum();
            assert_eq!(moved, 1920 * direction);
            assert_eq!(remainder, 0);
        }
    }

    #[test]
    fn all_four_handoffs_send_declared_target_coordinate_space() {
        let source = LayoutDevice {
            device_id: "here".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            enabled: true,
        };
        let input = Arc::new(DisplayInput {
            bounds: (0, 0, 2560, 1440),
            recorded: freesync_platform::MockInputAdapter::default(),
        });
        let core = FreeSyncCore::new(
            PlatformServices {
                input,
                ..PlatformServices::mock()
            },
            String::new(),
        )
        .unwrap();
        for direction in [
            EdgeDirection::Left,
            EdgeDirection::Right,
            EdgeDirection::Up,
            EdgeDirection::Down,
        ] {
            let (sender, mut receiver) = mpsc::channel(8);
            let mut active = Active {
                source: source.clone(),
                target: LayoutDevice {
                    device_id: "peer".into(),
                    ..source.clone()
                },
                sender,
                direction,
                held: Held::default(),
                anchor: (1280, 720),
                remote: (960, 540),
                motion_remainder: (0, 0),
                context: 1,
                bounds: (0, 0, 2560, 1440),
                motion: MotionDiagnostics::default(),
            };
            assert!(active.advance(&core, (1284, 724)));
            assert!(matches!(
                receiver.try_recv().unwrap(),
                SessionCommand::Input(InputMessage::MouseMove {
                    x: 963,
                    y: 543,
                    coordinate_space: Some(InputCoordinateSpace {
                        width: 1920,
                        height: 1080
                    })
                })
            ));
        }
    }

    #[test]
    fn slow_return_accumulates_through_guard_pixels_on_both_sides() {
        for delta in [1, 2] {
            for (direction, mut x, dx) in [
                (EdgeDirection::Right, 8, -delta),
                (EdgeDirection::Left, 91, delta),
                (EdgeDirection::Down, 8, -delta),
                (EdgeDirection::Up, 91, delta),
            ] {
                for _ in 1..8 / delta {
                    x = step_axis(direction, x, dx, 100).unwrap();
                }
                assert_eq!(step_axis(direction, x, dx, 100), None);
            }
        }
    }
    #[test]
    fn cross_screen_paste_is_bound_to_the_sender_and_consumes_one_press() {
        let input = Arc::new(freesync_platform::MockInputAdapter::default());
        let platform = PlatformServices {
            input: input.clone(),
            ..PlatformServices::mock()
        };
        let core = FreeSyncCore::new(platform, String::new()).unwrap();
        let mut injected = Injected::new(&core);
        let offers = FileOfferStore::new();
        offers.register_remote_clipboard(ClipboardOfferInfo {
            offer_id: "a".into(),
            session_id: "owner".into(),
            device_name: "peer".into(),
            kind: ClipboardOfferKind::Text {
                preview: "test".into(),
                length: 4,
            },
        });
        let mut key = |id: &str, name: &str, pressed: bool| {
            let payload = serde_json::to_vec(&BusinessMessage::Input(InputMessage::Key {
                key: name.into(),
                pressed,
            }))
            .unwrap();
            injected
                .receive(
                    SessionFrame {
                        channel: Channel::Input,
                        message_type: 1,
                        sequence: 1,
                        payload,
                    },
                    &offers,
                    id,
                )
                .unwrap()
        };
        assert!(key("other", "Control", true).is_none());
        assert!(key("other", "v", true).is_none());
        assert!(key("other", "v", false).is_none());
        assert!(key("other", "Control", false).is_none());
        // Non-owner session must NOT swallow Ctrl+V; 'v' down and up must be injected.
        let recorded = input.events();
        assert!(recorded.contains(&InputEvent::Key(KeyEvent {
            key: "v".into(),
            pressed: true,
        })));
        assert!(recorded.contains(&InputEvent::Key(KeyEvent {
            key: "v".into(),
            pressed: false,
        })));
        assert!(key("owner", "Control", true).is_none());
        assert_eq!(key("owner", "v", true).unwrap().offer_id, "a");
        assert!(key("owner", "v", true).is_none());
        assert!(key("owner", "v", false).is_none());
        assert!(key("owner", "Control", false).is_none());
    }

    #[test]
    fn release_only_outstanding_input_in_reverse_order() {
        let mut held = Held::default();
        let key = InputMessage::Key {
            key: "Control".into(),
            pressed: true,
        };
        let button = InputMessage::MouseButton {
            button: MouseButtonMessage::Right,
            pressed: true,
        };
        for m in [&key, &key, &button] {
            assert_eq!(outbound(map_input_message(m.clone()).unwrap()), *m);
            held.observe(m);
        }
        assert_eq!(held.0.len(), 2);
        held.observe(&InputMessage::MouseButton {
            button: MouseButtonMessage::Right,
            pressed: false,
        });
        assert_eq!(
            held.0,
            [InputMessage::Key {
                key: "Control".into(),
                pressed: false
            }]
        );
    }
    #[test]
    fn logical_edge_uses_physical_screen_and_rejects_ambiguity() {
        let here = LayoutDevice {
            device_id: "here".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            enabled: true,
        };
        let peer = LayoutDevice {
            device_id: "peer".into(),
            x: 1920,
            ..here.clone()
        };
        let mut screen = ScreenLayout {
            devices: vec![here, peer.clone()],
        };
        let pick = |s: &ScreenLayout| {
            select_target(s, "here", (0, 0, 1512, 982), (1511, 491))
                .map(|(_, d, (_, y))| (d.device_id.clone(), y))
        };
        assert_eq!(pick(&screen), Some(("peer".into(), 540)));
        for pos in [(1512, 491), (1511, -1), (1511, 982)] {
            assert!(select_target(&screen, "here", (0, 0, 1512, 982), pos).is_none());
        }
        screen.devices.push(LayoutDevice {
            device_id: "other".into(),
            ..peer
        });
        assert!(pick(&screen).is_none());
    }

    #[test]
    fn vertical_edges_map_offsets_and_reject_corner_ambiguity() {
        let here = LayoutDevice {
            device_id: "here".into(),
            x: -200,
            y: -300,
            width: 1920,
            height: 1080,
            enabled: true,
        };
        for (dy, cursor, expected_y) in [(-1080, (756, 0), 1072), (1080, (756, 981), 8)] {
            let peer = LayoutDevice {
                device_id: "peer".into(),
                y: here.y + dy,
                ..here.clone()
            };
            let mut screen = ScreenLayout {
                devices: vec![here.clone(), peer],
            };
            let (_, picked, entry) =
                select_target(&screen, "here", (0, 0, 1512, 982), cursor).unwrap();
            assert_eq!(picked.device_id, "peer");
            assert_eq!(entry, (960, expected_y));
            screen.devices.push(LayoutDevice {
                device_id: "right".into(),
                x: here.x + 1920,
                ..here.clone()
            });
            assert!(select_target(&screen, "here", (0, 0, 1512, 982), (1511, cursor.1)).is_none());
        }
    }

    #[test]
    fn return_cursor_respects_layout_scaling_and_all_four_edges() {
        let source = LayoutDevice {
            device_id: "here".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            enabled: true,
        };
        let (sender, _) = mpsc::channel(8);
        for (direction, x, y, remote, expected) in [
            (EdgeDirection::Right, 1920, 0, (0, 540), (1504, 491)),
            (EdgeDirection::Left, -1920, 0, (1919, 540), (8, 491)),
            (EdgeDirection::Down, 0, 1080, (960, 0), (756, 974)),
            (EdgeDirection::Up, 0, -1080, (960, 1079), (756, 8)),
        ] {
            let active = Active {
                source: source.clone(),
                target: LayoutDevice {
                    device_id: "peer".into(),
                    x,
                    y,
                    ..source.clone()
                },
                sender: sender.clone(),
                direction,
                held: Held::default(),
                anchor: (756, 491),
                remote,
                motion_remainder: (0, 0),
                context: 1,
                bounds: (0, 0, 1512, 982),
                motion: MotionDiagnostics::default(),
            };
            assert_eq!(active.return_cursor(active.bounds), expected);
        }
    }
}
