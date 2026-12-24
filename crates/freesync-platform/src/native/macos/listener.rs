use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, SyncSender},
};
use std::time::Duration;

use core_foundation::{
    base::TCFType,
    runloop::{CFRunLoop, CFRunLoopRunResult},
    string::CFString,
};
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventType, EventField, KeyCode,
};

use super::{MAC_KEYS, modifier_flag};
use crate::{InputEvent, KeyEvent, MouseButton, MouseButtonEvent, PlatformError, PlatformResult};

pub(super) const REMOTE_INPUT: i64 = 0x4653_594E_4301;
pub(super) const PASTE_REPLAY: i64 = 0x4653_594E_4302;

// Session taps support a regular user process. Handoff runs before paste so
// only a local shortcut can request a paste via this listener.
pub(super) fn start_handoff() -> PlatformResult<(Receiver<InputEvent>, Arc<AtomicBool>)> {
    use CGEventType::*;
    start(
        "freesync-macos-handoff",
        CGEventTapPlacement::HeadInsertEventTap,
        vec![
            KeyDown,
            KeyUp,
            FlagsChanged,
            LeftMouseDown,
            LeftMouseUp,
            RightMouseDown,
            RightMouseUp,
            OtherMouseDown,
            OtherMouseUp,
            ScrollWheel,
        ],
        |kind, event, enabled| {
            if matches!(kind, ScrollWheel) {
                let continuous = event
                    .get_integer_value_field(EventField::SCROLL_WHEEL_EVENT_IS_CONTINUOUS)
                    != 0;
                let (x_field, y_field) = if continuous {
                    (
                        EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_2,
                        EventField::SCROLL_WHEEL_EVENT_POINT_DELTA_AXIS_1,
                    )
                } else {
                    (
                        EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_2,
                        EventField::SCROLL_WHEEL_EVENT_DELTA_AXIS_1,
                    )
                };
                return scroll_event(
                    event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA),
                    event.get_integer_value_field(x_field),
                    event.get_integer_value_field(y_field),
                    continuous,
                );
            }
            let field = match kind {
                KeyDown | KeyUp | FlagsChanged => EventField::KEYBOARD_EVENT_KEYCODE,
                _ => EventField::MOUSE_EVENT_BUTTON_NUMBER,
            };
            if matches!(kind, KeyDown)
                && local_navigation(
                    event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA),
                    event.get_integer_value_field(field),
                    event.get_flags(),
                )
            {
                // Fail open in the tap itself; the switcher will release all
                // outstanding peer modifiers on its next tick.
                enabled.store(false, Ordering::Release);
                return None;
            }
            handoff_event(
                kind,
                event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA),
                event.get_integer_value_field(field),
                event.get_flags(),
            )
        },
    )
}

fn scroll_event(tag: i64, horizontal: i64, vertical: i64, continuous: bool) -> Option<InputEvent> {
    if matches!(tag, REMOTE_INPUT | PASTE_REPLAY) {
        return None;
    }
    let scale = if continuous { 1 } else { 120 };
    let bounded = |delta: i64| {
        delta
            .saturating_mul(scale)
            .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
    };
    let (delta_x, delta_y) = (bounded(horizontal.saturating_neg()), bounded(vertical));
    (delta_x != 0 || delta_y != 0).then_some(InputEvent::Scroll(crate::ScrollEvent {
        delta_x,
        delta_y,
        unit: if continuous {
            crate::ScrollUnit::Pixels
        } else {
            crate::ScrollUnit::Wheel
        },
    }))
}

pub(super) fn start_paste() -> PlatformResult<(Receiver<()>, Arc<AtomicBool>)> {
    start(
        "freesync-macos-paste",
        CGEventTapPlacement::TailAppendEventTap,
        vec![CGEventType::KeyDown],
        |_, event, _| {
            (is_paste(
                event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA),
                event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE),
                event.get_integer_value_field(EventField::KEYBOARD_EVENT_AUTOREPEAT),
                event.get_flags(),
            ) && super::local_frontmost().is_some())
            .then_some(())
        },
    )
}

fn local_navigation(tag: i64, code: i64, flags: CGEventFlags) -> bool {
    if matches!(tag, REMOTE_INPUT | PASTE_REPLAY) {
        return false;
    }
    let cmd = flags.contains(CGEventFlags::CGEventFlagCommand);
    let ctrl = flags.contains(CGEventFlags::CGEventFlagControl);
    let alt = flags.contains(CGEventFlags::CGEventFlagAlternate);
    // Cmd+Tab, Cmd+Space, Ctrl+arrows, Ctrl+Cmd+F and Ctrl+Option+Esc.
    (cmd && matches!(code, 0x30 | 0x31))
        || (ctrl && matches!(code, 0x7b..=0x7e))
        || (ctrl && cmd && code == 0x03)
        || (ctrl && alt && code == 0x35)
}

fn is_paste(tag: i64, code: i64, autorepeat: i64, flags: CGEventFlags) -> bool {
    !matches!(tag, REMOTE_INPUT | PASTE_REPLAY)
        && autorepeat == 0
        && code == 0x09
        && flags.contains(CGEventFlags::CGEventFlagCommand)
        && !flags.intersects(
            CGEventFlags::CGEventFlagShift
                | CGEventFlags::CGEventFlagAlternate
                | CGEventFlags::CGEventFlagControl,
        )
}

fn start<T: Send + 'static>(
    name: &str,
    placement: CGEventTapPlacement,
    events: Vec<CGEventType>,
    map: fn(CGEventType, &CGEvent, &AtomicBool) -> Option<T>,
) -> PlatformResult<(Receiver<T>, Arc<AtomicBool>)> {
    let (sender, receiver) = mpsc::sync_channel(128);
    let (ready, started) = mpsc::sync_channel(1);
    let enabled = Arc::new(AtomicBool::new(false));
    let owner = Arc::downgrade(&enabled);
    std::thread::Builder::new()
        .name(name.to_owned())
        .spawn(move || {
            let Ok(tap) = CGEventTap::new(
                CGEventTapLocation::Session,
                placement,
                CGEventTapOptions::Default,
                events,
                |_proxy, kind, event| {
                    let enabled = owner.upgrade()?;
                    if matches!(
                        kind,
                        CGEventType::TapDisabledByTimeout | CGEventType::TapDisabledByUserInput
                    ) {
                        enabled.store(false, Ordering::Release);
                        CFRunLoop::get_current().stop();
                    } else if relay(&enabled, &sender, || map(kind, event, &enabled)) {
                        // core-graphics 0.24 returns the original event for None.
                        // Null it only after the receiver accepted the forwarded input.
                        event.set_type(CGEventType::Null);
                    }
                    None
                },
            ) else {
                return;
            };
            let Ok(source) = tap.mach_port.create_runloop_source(0) else {
                return;
            };
            let current = CFRunLoop::get_current();
            let mode = CFString::new("kCFRunLoopDefaultMode");
            current.add_source(&source, mode.as_concrete_TypeRef());
            tap.enable();
            if ready.send(()).is_ok() {
                while owner.strong_count() != 0 {
                    let result = CFRunLoop::run_in_mode(
                        mode.as_concrete_TypeRef(),
                        Duration::from_millis(250),
                        false,
                    );
                    if matches!(
                        result,
                        CFRunLoopRunResult::Stopped | CFRunLoopRunResult::Finished
                    ) {
                        break;
                    }
                }
            }
            current.remove_source(&source, mode.as_concrete_TypeRef());
            if let Some(enabled) = owner.upgrade() {
                enabled.store(false, Ordering::Release);
            }
        })?;
    started.recv_timeout(Duration::from_secs(2)).map_err(|_| {
        PlatformError::Unsupported(
            "无法启动 macOS 输入监听，请检查 FreeSync 的辅助功能与输入监控权限".to_owned(),
        )
    })?;
    Ok((receiver, enabled))
}

fn relay<T>(enabled: &AtomicBool, sender: &SyncSender<T>, map: impl FnOnce() -> Option<T>) -> bool {
    // Disabled listeners never inspect the input. Never block the system event tap.
    if !enabled.load(Ordering::Acquire) {
        return false;
    }
    let Some(event) = map() else {
        return false;
    };
    if !enabled.load(Ordering::Acquire) {
        return false;
    }
    if sender.try_send(event).is_err() {
        enabled.store(false, Ordering::Release);
        return false;
    }
    true
}

fn handoff_event(
    kind: CGEventType,
    tag: i64,
    number: i64,
    flags: CGEventFlags,
) -> Option<InputEvent> {
    use CGEventType::*;
    if matches!(tag, REMOTE_INPUT | PASTE_REPLAY) {
        return None;
    }
    let button = match kind {
        KeyDown | KeyUp | FlagsChanged => {
            let code = u16::try_from(number).ok()?;
            let key = match code {
                KeyCode::SHIFT | KeyCode::RIGHT_SHIFT => "Shift",
                KeyCode::OPTION | KeyCode::RIGHT_OPTION => "Alt",
                KeyCode::COMMAND
                | KeyCode::RIGHT_COMMAND
                | KeyCode::CONTROL
                | KeyCode::RIGHT_CONTROL => "Control",
                _ => MAC_KEYS
                    .iter()
                    .find_map(|&(key, name)| (key == code).then_some(name))?,
            };
            let pressed = match kind {
                FlagsChanged if key == "Control" => flags.intersects(
                    CGEventFlags::CGEventFlagCommand | CGEventFlags::CGEventFlagControl,
                ),
                FlagsChanged => flags.contains(modifier_flag(code)?),
                _ => matches!(kind, KeyDown),
            };
            return Some(InputEvent::Key(KeyEvent {
                key: key.to_owned(),
                pressed,
            }));
        }
        LeftMouseDown | LeftMouseUp => MouseButton::Left,
        RightMouseDown | RightMouseUp => MouseButton::Right,
        OtherMouseDown | OtherMouseUp => match u8::try_from(number).ok()? {
            0 | 1 => return None,
            2 => MouseButton::Middle,
            // macOS reports extra side buttons starting at 3; normalize to
            // cross-platform 1-based XButton numbering (1=Back, 2=Forward).
            number => MouseButton::Other(number - 2),
        },
        _ => return None,
    };
    Some(InputEvent::MouseButton(MouseButtonEvent {
        button,
        pressed: matches!(kind, LeftMouseDown | RightMouseDown | OtherMouseDown),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use CGEventType::*;

    fn key(key: &str, pressed: bool) -> Option<InputEvent> {
        Some(InputEvent::Key(KeyEvent {
            key: key.to_owned(),
            pressed,
        }))
    }

    #[test]
    fn wheel_and_trackpad_capture_preserve_axes_units_and_do_not_reenter_capture() {
        for (continuous, x, y, expected_x, expected_y, unit) in [
            (false, 1, -2, -120, -240, crate::ScrollUnit::Wheel),
            (true, -3, 5, 3, 5, crate::ScrollUnit::Pixels),
        ] {
            assert_eq!(
                scroll_event(0, x, y, continuous),
                Some(InputEvent::Scroll(crate::ScrollEvent {
                    delta_x: expected_x,
                    delta_y: expected_y,
                    unit
                }))
            );
            assert!(scroll_event(REMOTE_INPUT, x, y, continuous).is_none());
            assert!(scroll_event(PASTE_REPLAY, x, y, continuous).is_none());
        }
        assert!(scroll_event(0, 0, 0, true).is_none());
    }

    #[test]
    fn disabled_or_unavailable_routes_leave_local_input_alone() {
        let (sender, receiver) = mpsc::sync_channel(1);
        let enabled = AtomicBool::new(false);
        assert!(!relay(&enabled, &sender, || panic!(
            "disabled tap inspected input"
        )));
        enabled.store(true, Ordering::Release);
        assert!(!relay(&enabled, &sender, || None));
        assert!(relay(&enabled, &sender, || Some(1)));
        assert!(!relay(&enabled, &sender, || Some(2)));
        assert!(!enabled.load(Ordering::Acquire));
        assert_eq!(receiver.try_recv().unwrap(), 1);
        drop(receiver);
        enabled.store(true, Ordering::Release);
        assert!(!relay(&enabled, &sender, || Some(3)));
        assert!(!enabled.load(Ordering::Acquire));
    }

    #[test]
    fn desktop_shortcuts_escape_capture_but_remote_events_never_do() {
        let cmd = CGEventFlags::CGEventFlagCommand;
        let ctrl = CGEventFlags::CGEventFlagControl;
        let alt = CGEventFlags::CGEventFlagAlternate;
        for (key, flags) in [
            (0x30, cmd),
            (0x31, cmd),
            (0x7b, ctrl),
            (0x7c, ctrl),
            (3, cmd | ctrl),
            (0x35, ctrl | alt),
        ] {
            assert!(local_navigation(0, key, flags));
            assert!(!local_navigation(REMOTE_INPUT, key, flags));
            assert!(!local_navigation(0, key, CGEventFlags::empty()));
        }
        assert!(!local_navigation(0, 0x09, cmd));
        assert!(super::super::is_remote_desktop("com.microsoft.rdc.macos"));
        assert!(!super::super::is_remote_desktop("com.microsoft.Word"));
    }

    #[test]
    fn remote_shortcut_does_not_reenter_either_listener() {
        let cmd = CGEventFlags::CGEventFlagCommand;
        assert!(is_paste(0, 0x09, 0, cmd));
        assert!(!is_paste(0, 0x09, 1, cmd));
        assert!(!is_paste(REMOTE_INPUT, 0x09, 0, cmd));
        assert!(!is_paste(PASTE_REPLAY, 0x09, 0, cmd));
        assert!(!is_paste(0, 0x09, 0, CGEventFlags::empty()));
        assert!(!is_paste(0, 0x08, 0, cmd));
        for tag in [REMOTE_INPUT, PASTE_REPLAY] {
            assert_eq!(handoff_event(KeyDown, tag, 0x09, cmd), None);
            assert_eq!(handoff_event(LeftMouseDown, tag, 0, cmd), None);
        }
    }

    #[test]
    fn handoff_forwards_shortcut_and_releases_both_sides() {
        let empty = CGEventFlags::empty();
        for (code, flags, expected) in [
            (
                KeyCode::COMMAND,
                CGEventFlags::CGEventFlagCommand,
                "Control",
            ),
            (
                KeyCode::RIGHT_CONTROL,
                CGEventFlags::CGEventFlagControl,
                "Control",
            ),
            (
                KeyCode::RIGHT_SHIFT,
                CGEventFlags::CGEventFlagShift,
                "Shift",
            ),
            (KeyCode::OPTION, CGEventFlags::CGEventFlagAlternate, "Alt"),
        ] {
            let code = i64::from(code);
            assert_eq!(
                handoff_event(FlagsChanged, 0, code, flags),
                key(expected, true)
            );
            assert_eq!(handoff_event(KeyDown, 0, 0x09, flags), key("v", true));
            assert_eq!(handoff_event(KeyUp, 0, 0x09, flags), key("v", false));
            assert_eq!(
                handoff_event(FlagsChanged, 0, code, empty),
                key(expected, false)
            );
        }
        assert_eq!(handoff_event(KeyDown, 0, -1, empty), None);
        assert_eq!(
            handoff_event(FlagsChanged, 0, i64::from(KeyCode::FUNCTION), empty),
            None
        );
    }

    #[test]
    fn mouse_buttons_round_trip_without_forwarding_pointer_motion() {
        let flags = CGEventFlags::empty();
        for (down, up, number, button) in [
            (LeftMouseDown, LeftMouseUp, 0, MouseButton::Left),
            (RightMouseDown, RightMouseUp, 1, MouseButton::Right),
            (OtherMouseDown, OtherMouseUp, 2, MouseButton::Middle),
            (OtherMouseDown, OtherMouseUp, 3, MouseButton::Other(1)),
            (OtherMouseDown, OtherMouseUp, 4, MouseButton::Other(2)),
        ] {
            for (kind, pressed) in [(down, true), (up, false)] {
                assert_eq!(
                    handoff_event(kind, 0, number, flags),
                    Some(InputEvent::MouseButton(MouseButtonEvent {
                        button,
                        pressed
                    }))
                );
            }
        }
        assert_eq!(handoff_event(MouseMoved, 0, 0, flags), None);
        assert_eq!(handoff_event(OtherMouseDown, 0, 256, flags), None);
    }
}
