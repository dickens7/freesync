use super::*;
use freesync_protocol::LayoutDevice;
use std::sync::{atomic::Ordering, mpsc::TryRecvError};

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
            InputMessage::MouseMove { .. } => return,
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
}

impl<'a> Injected<'a> {
    pub(super) fn new(core: &'a FreeSyncCore) -> Self {
        Self {
            core,
            held: Held::default(),
            consuming_v: false,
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
        self.core
            .inject_input(map_input_message(message.clone())?)
            .map_err(|e| e.to_string())?;
        self.held.observe(&message);
        Ok(None)
    }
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
        InputEvent::MouseMove(MouseMoveEvent { x, y }) => InputMessage::MouseMove { x, y },
    }
}

struct Active {
    target: LayoutDevice,
    sender: mpsc::Sender<SessionCommand>,
    direction: EdgeDirection,
    held: Held,
    anchor: (i32, i32),
    remote: (i32, i32),
    context: u64,
    bounds: (i32, i32, u32, u32),
}

fn step_x(direction: EdgeDirection, prev: i32, delta: i32, width: i32) -> Option<i32> {
    let x = prev.saturating_add(delta).clamp(0, width - 1);
    match direction {
        EdgeDirection::Right if x == 0 => None,
        EdgeDirection::Left if x == width - 1 => None,
        _ => Some(x),
    }
}

impl Active {
    fn send(&mut self, message: InputMessage) -> bool {
        let Ok(permit) = self.sender.try_reserve() else {
            return false;
        };
        self.held.observe(&message);
        permit.send(SessionCommand::Input(message));
        true
    }

    fn advance(&mut self, core: &FreeSyncCore, cursor: (i32, i32)) -> bool {
        let dx = cursor.0.saturating_sub(self.anchor.0);
        let dy = cursor.1.saturating_sub(self.anchor.1);
        if (dx, dy) == (0, 0) {
            return true;
        }
        let (w, h) = (self.target.width as i32, self.target.height as i32);
        let Some(x) = step_x(self.direction, self.remote.0, dx, w) else {
            return false;
        };
        // Only guard the injected pixel. Logical motion must accumulate even
        // when the user moves back across the guard a single pixel at a time.
        self.remote = (x, self.remote.1.saturating_add(dy).clamp(0, h - 1));
        self.send(InputMessage::MouseMove {
            x: x.clamp(3, w - 4),
            y: self.remote.1,
        }) && core.warp_cursor(self.anchor.0, self.anchor.1).is_ok()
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

fn select_target<'a>(
    layout: &'a ScreenLayout,
    local_id: &str,
    bounds: (i32, i32, u32, u32),
    cursor: (i32, i32),
) -> Option<(EdgeDirection, &'a LayoutDevice, i32)> {
    let (sx, sy, width, height) = bounds;
    let local = layout.devices.iter().find(|d| d.device_id == local_id)?;
    if !local.enabled
        || width < 20
        || width > i32::MAX as u32
        || !(0..i64::from(width)).contains(&(i64::from(cursor.0) - i64::from(sx)))
        || !(0..i64::from(height)).contains(&(i64::from(cursor.1) - i64::from(sy)))
    {
        return None;
    }
    let y = i64::from(local.y)
        + i64::from(cursor.1.saturating_sub(sy)) * i64::from(local.height) / i64::from(height);
    let direction = if cursor.0 >= sx.saturating_add(width as i32 - 2) {
        EdgeDirection::Right
    } else if cursor.0 <= sx.saturating_add(1) {
        EdgeDirection::Left
    } else {
        return None;
    };
    let mut candidates = layout.devices.iter().filter(|d| {
        let dy = y - i64::from(d.y);
        d.enabled
            && d.device_id != local_id
            && dy >= 0
            && dy < i64::from(d.height)
            && (16..=65536).contains(&d.width)
            && (16..=65536).contains(&d.height)
            && match direction {
                EdgeDirection::Right => {
                    i64::from(d.x) == i64::from(local.x) + i64::from(local.width)
                }
                EdgeDirection::Left => i64::from(d.x) + i64::from(d.width) == i64::from(local.x),
            }
    });
    let target = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    Some((direction, target, (y - i64::from(target.y)) as i32))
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
            tokio::time::sleep(Duration::from_millis(100)).await;
            continue;
        }
        if listener.is_none() {
            match core.start_handoff_listener() {
                Ok(pair) => listener = Some(pair),
                Err(error) => {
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
            let same_desktop = enabled.load(Ordering::Acquire)
                && geometry
                    .as_ref()
                    .is_ok_and(|(bounds, _)| *bounds == current.bounds)
                && core.platform().input.handoff_context().ok().flatten() == Some(current.context);
            let mut keep = same_desktop
                && screen.devices.contains(&current.target)
                && screen
                    .devices
                    .iter()
                    .any(|d| d.device_id == local_device_id && d.enabled)
                && sessions
                    .input_sender(&current.target.device_id)
                    .is_some_and(|sender| sender.same_channel(&current.sender))
                && geometry
                    .as_ref()
                    .is_ok_and(|(_, cursor)| current.advance(&core, *cursor));
            while keep {
                match events.try_recv() {
                    Ok(event) => keep = current.send(outbound(event)),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => keep = false,
                }
            }
            if !keep {
                enabled.store(false, Ordering::Release);
                let previous = active.take().expect("active handoff");
                needs_interior = !same_desktop;
                if same_desktop && let Ok(((sx, sy, w, h), _)) = geometry {
                    let _ = core.warp_cursor(
                        local_edge_anchor(sx, w, previous.direction),
                        sy.saturating_add(previous.remote.1.min(h.saturating_sub(1) as i32)),
                    );
                }
                previous.finish().await;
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
            needs_interior = !(8..bounds.2 as i32 - 7).contains(&x);
            continue;
        }
        let Some((direction, target, y)) = select_target(&screen, &local_device_id, bounds, cursor)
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
            listener = None;
            continue;
        }
        let x = match direction {
            EdgeDirection::Right => 8,
            EdgeDirection::Left => target.width as i32 - 8,
        };
        let anchor = (
            bounds.0 + bounds.2 as i32 / 2,
            bounds.1 + bounds.3 as i32 / 2,
        );
        if sender
            .try_send(SessionCommand::Input(InputMessage::MouseMove { x, y }))
            .is_err()
            || core.warp_cursor(anchor.0, anchor.1).is_err()
        {
            continue;
        }
        active = Some(Active {
            target: target.clone(),
            sender,
            direction,
            held: Held::default(),
            anchor,
            remote: (x, y),
            context,
            bounds,
        });
        enabled.store(true, Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn slow_return_accumulates_through_guard_pixels_on_both_sides() {
        for delta in [1, 2] {
            for (direction, mut x, dx) in [
                (EdgeDirection::Right, 8, -delta),
                (EdgeDirection::Left, 91, delta),
            ] {
                for _ in 1..8 / delta {
                    x = step_x(direction, x, dx, 100).unwrap();
                }
                assert_eq!(step_x(direction, x, dx, 100), None);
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
                .map(|(_, d, y)| (d.device_id.clone(), y))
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
}
