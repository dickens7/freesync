use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, atomic::AtomicBool, mpsc};

use core_graphics::{
    display::CGDisplay,
    event::{CGEvent, CGEventTapLocation, CGEventType, CGMouseButton, KeyCode},
    event::{CGEventFlags, EventField, ScrollEventUnit},
    event_source::{CGEventSource, CGEventSourceStateID},
    geometry::CGPoint,
};

use crate::{
    FilesystemAdapter, InputAdapter, InputEvent, MouseButton, PlatformError, PlatformResult,
    SystemAdapter,
};

mod clipboard;
mod listener;

fn is_remote_desktop(bundle: &str) -> bool {
    matches!(
        bundle,
        "com.microsoft.rdc.macos"
            | "com.microsoft.rdc.mac"
            | "com.microsoft.rdc.osx.beta"
            | "com.microsoft.rdc.macos.beta"
    )
}

// An RDP client already transports the user's keyboard and mouse. Starting
// another capture here can strand the keyboard in the remote session.
fn local_frontmost() -> Option<u64> {
    objc2::rc::autoreleasepool(|_| {
        let app = objc2_app_kit::NSWorkspace::sharedWorkspace().frontmostApplication()?;
        if app
            .bundleIdentifier()
            .is_some_and(|id| is_remote_desktop(&id.to_string()))
        {
            return None;
        }
        u64::try_from(app.processIdentifier())
            .ok()
            .filter(|pid| *pid > 0)
    })
}

// A multi-GiB transfer may outlive a window, even in the same application.
// Query window metadata only at paste start and completion. No screen pixels
// or titles are needed. The CFArray is untyped, so use a checked plist decode.
fn paste_window() -> Option<u64> {
    use core_foundation::{base::TCFType, propertylist};
    use core_graphics::window::{
        copy_window_info, kCGNullWindowID, kCGWindowListExcludeDesktopElements,
        kCGWindowListOptionOnScreenOnly,
    };
    let pid = local_frontmost()?;
    let windows = copy_window_info(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
        kCGNullWindowID,
    )?;
    let data = propertylist::create_data(
        windows.as_CFTypeRef(),
        propertylist::kCFPropertyListBinaryFormat_v1_0,
    )
    .ok()?;
    let list = plist::Value::from_reader(std::io::Cursor::new(data.bytes())).ok()?;
    let id = list.as_array()?.iter().find_map(|item| {
        let dict = item.as_dictionary()?;
        if dict.get("kCGWindowOwnerPID")?.as_unsigned_integer()? != pid
            || dict.get("kCGWindowLayer")?.as_signed_integer()? != 0
        {
            return None;
        }
        dict.get("kCGWindowNumber")?.as_unsigned_integer()
    })?;
    (id > 0 && id <= u64::from(u32::MAX) && local_frontmost() == Some(pid))
        .then_some((pid << 32) | id)
}

#[derive(Default)]
pub struct MacInputAdapter {
    cursor: Mutex<Option<(f64, f64)>>,
    modifiers: Mutex<CGEventFlags>,
    held_buttons: Mutex<u8>,
    scroll_remainder: Mutex<(i64, i64)>,
}

const LEFT_BUTTON_BIT: u8 = 1 << 0;
const RIGHT_BUTTON_BIT: u8 = 1 << 1;
const OTHER_BUTTON_BIT: u8 = 1 << 2;

fn button_bit(button: MouseButton) -> u8 {
    match button {
        MouseButton::Left => LEFT_BUTTON_BIT,
        MouseButton::Right => RIGHT_BUTTON_BIT,
        MouseButton::Middle | MouseButton::Other(_) => OTHER_BUTTON_BIT,
    }
}

fn mouse_move_event_type(held_buttons: u8) -> (CGEventType, CGMouseButton) {
    if held_buttons & LEFT_BUTTON_BIT != 0 {
        (CGEventType::LeftMouseDragged, CGMouseButton::Left)
    } else if held_buttons & RIGHT_BUTTON_BIT != 0 {
        (CGEventType::RightMouseDragged, CGMouseButton::Right)
    } else if held_buttons & OTHER_BUTTON_BIT != 0 {
        (CGEventType::OtherMouseDragged, CGMouseButton::Center)
    } else {
        (CGEventType::MouseMoved, CGMouseButton::Left)
    }
}

fn macos_other_button_number(button: u8) -> i64 {
    i64::from(button).saturating_add(2)
}

impl InputAdapter for MacInputAdapter {
    fn handoff_context(&self) -> PlatformResult<Option<u64>> {
        Ok(local_frontmost())
    }

    fn paste_target(&self) -> Option<u64> {
        paste_window()
    }

    fn can_start_handoff(&self) -> bool {
        // Check both modifiers and pressed mouse buttons before moving ownership
        // so dragging a window to a screen edge never strands MouseUp on the peer.
        if objc2_app_kit::NSEvent::pressedMouseButtons() != 0 {
            return false;
        }
        // Session flags may lag the physical device, particularly after a
        // remote input event. Check both before moving ownership.
        [
            CGEventSourceStateID::HIDSystemState,
            CGEventSourceStateID::CombinedSessionState,
        ]
        .into_iter()
        .all(|state| {
            CGEventSource::new(state)
                .and_then(CGEvent::new)
                .is_ok_and(|e| handoff_modifiers_clear(e.get_flags()))
        })
    }

    fn inject(&self, event: InputEvent) -> PlatformResult<()> {
        let source = CGEventSource::new(CGEventSourceStateID::CombinedSessionState)
            .map_err(|_| accessibility_error())?;

        match event {
            InputEvent::Key(event) => {
                inject_key(source, &event.key, event.pressed, &self.modifiers)
            }
            InputEvent::MouseMove(event) => {
                let held = *self
                    .held_buttons
                    .lock()
                    .expect("macOS mouse buttons mutex poisoned");
                let (event_type, cg_button) = mouse_move_event_type(held);
                let event = CGEvent::new_mouse_event(
                    source,
                    event_type,
                    CGPoint::new(event.x as f64, event.y as f64),
                    cg_button,
                )
                .map_err(|_| accessibility_error())?;
                post_remote_input(&event);
                *self
                    .cursor
                    .lock()
                    .expect("macOS input cursor mutex poisoned") =
                    Some((event.location().x, event.location().y));
                Ok(())
            }
            InputEvent::MouseButton(event) => {
                let mut held = self
                    .held_buttons
                    .lock()
                    .expect("macOS mouse buttons mutex poisoned");
                let bit = button_bit(event.button);
                if event.pressed {
                    *held |= bit;
                } else {
                    *held &= !bit;
                }
                drop(held);
                let position = CGEvent::new(source.clone())
                    .map(|current| (current.location().x, current.location().y))
                    .ok()
                    .or_else(|| {
                        *self
                            .cursor
                            .lock()
                            .expect("macOS input cursor mutex poisoned")
                    })
                    .unwrap_or((0.0, 0.0));
                inject_mouse_button(
                    source,
                    event.button,
                    event.pressed,
                    CGPoint::new(position.0, position.1),
                )
            }
            InputEvent::Scroll(event) => {
                let (x, y, unit) = match event.unit {
                    crate::ScrollUnit::Pixels => {
                        (event.delta_x, event.delta_y, ScrollEventUnit::PIXEL)
                    }
                    crate::ScrollUnit::Wheel => {
                        let mut remainder = self
                            .scroll_remainder
                            .lock()
                            .expect("macOS scroll mutex poisoned");
                        (
                            scroll_lines(event.delta_x, &mut remainder.0),
                            scroll_lines(event.delta_y, &mut remainder.1),
                            ScrollEventUnit::LINE,
                        )
                    }
                };
                if x == 0 && y == 0 {
                    return Ok(());
                }
                let event = CGEvent::new_scroll_event(source, unit, 2, y, x.saturating_neg(), 0)
                    .map_err(|_| accessibility_error())?;
                event.set_flags(
                    *self
                        .modifiers
                        .lock()
                        .expect("macOS modifiers mutex poisoned"),
                );
                post_remote_input(&event);
                Ok(())
            }
        }
    }

    fn cursor_position(&self) -> PlatformResult<(i32, i32)> {
        let source = CGEventSource::new(CGEventSourceStateID::CombinedSessionState)
            .map_err(|_| accessibility_error())?;
        let event = CGEvent::new(source).map_err(|_| accessibility_error())?;
        Ok((
            event.location().x.round() as i32,
            event.location().y.round() as i32,
        ))
    }

    fn warp_cursor(&self, x: i32, y: i32) -> PlatformResult<()> {
        let point = CGPoint::new(x as f64, y as f64);
        CGDisplay::warp_mouse_cursor_position(point).map_err(|_| accessibility_error())?;
        // Warping does not disassociate the mouse. Leave its association
        // unchanged when recentering during an active handoff.
        *self
            .cursor
            .lock()
            .expect("macOS input cursor mutex poisoned") = Some((point.x, point.y));
        Ok(())
    }

    fn screen_bounds(&self) -> PlatformResult<(i32, i32, u32, u32)> {
        let bounds = CGDisplay::main().bounds();
        Ok((
            bounds.origin.x.round() as i32,
            bounds.origin.y.round() as i32,
            bounds.size.width.round() as u32,
            bounds.size.height.round() as u32,
        ))
    }

    fn start_paste_listener(&self) -> PlatformResult<(mpsc::Receiver<()>, Arc<AtomicBool>)> {
        listener::start_paste()
    }

    fn start_handoff_listener(
        &self,
    ) -> PlatformResult<(mpsc::Receiver<InputEvent>, Arc<AtomicBool>)> {
        listener::start_handoff()
    }

    fn replay_paste(&self) -> PlatformResult<()> {
        // A delayed replay may happen minutes after the user released Cmd.
        // Posting Cmd on both V events with the combined source leaves the
        // session's virtual Cmd key down. Keep replay state private and
        // restore the observed flags on key-up, including any physical Cmd.
        let flags = CGEventSource::new(CGEventSourceStateID::CombinedSessionState)
            .and_then(CGEvent::new)
            .map_err(|_| accessibility_error())?
            .get_flags();
        let source =
            CGEventSource::new(CGEventSourceStateID::Private).map_err(|_| accessibility_error())?;
        let down = CGEvent::new_keyboard_event(source.clone(), 0x09, true)
            .map_err(|_| accessibility_error())?;
        let up =
            CGEvent::new_keyboard_event(source, 0x09, false).map_err(|_| accessibility_error())?;
        down.set_flags(CGEventFlags::CGEventFlagCommand);
        up.set_flags(flags);
        for event in [down, up] {
            event.set_integer_value_field(
                EventField::EVENT_SOURCE_USER_DATA,
                listener::PASTE_REPLAY,
            );
            event.post(CGEventTapLocation::Session);
        }
        Ok(())
    }
}

fn scroll_lines(delta: i32, remainder: &mut i64) -> i32 {
    let total = i64::from(delta) + *remainder;
    *remainder = total % 120;
    (total / 120).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

fn handoff_modifiers_clear(flags: CGEventFlags) -> bool {
    !flags.intersects(
        CGEventFlags::CGEventFlagCommand
            | CGEventFlags::CGEventFlagControl
            | CGEventFlags::CGEventFlagAlternate
            | CGEventFlags::CGEventFlagShift,
    )
}

fn post_remote_input(event: &CGEvent) {
    event.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, listener::REMOTE_INPUT);
    event.post(CGEventTapLocation::Session);
}

fn inject_key(
    source: CGEventSource,
    key: &str,
    pressed: bool,
    modifiers: &Mutex<CGEventFlags>,
) -> PlatformResult<()> {
    let mut flags = modifiers
        .lock()
        .expect("macOS input modifiers mutex poisoned");
    let event = if let Some(code) = mac_key_code(key) {
        // The cross-platform shortcut modifier is Control on the wire.
        let code = match code {
            KeyCode::CONTROL | KeyCode::RIGHT_CONTROL => KeyCode::COMMAND,
            other => other,
        };
        let event = CGEvent::new_keyboard_event(source, code, pressed)
            .map_err(|_| accessibility_error())?;
        if let Some(modifier) = modifier_flag(code) {
            flags.set(modifier, pressed);
        }
        event
    } else if key.chars().count() == 1 {
        let event =
            CGEvent::new_keyboard_event(source, 0, pressed).map_err(|_| accessibility_error())?;
        event.set_string(key);
        event
    } else {
        return Err(PlatformError::Unsupported(
            "macOS key is not mapped".to_owned(),
        ));
    };
    event.set_flags(*flags);
    post_remote_input(&event);
    Ok(())
}

fn modifier_flag(code: u16) -> Option<CGEventFlags> {
    match code {
        KeyCode::COMMAND | KeyCode::RIGHT_COMMAND => Some(CGEventFlags::CGEventFlagCommand),
        KeyCode::CONTROL | KeyCode::RIGHT_CONTROL => Some(CGEventFlags::CGEventFlagControl),
        KeyCode::SHIFT | KeyCode::RIGHT_SHIFT => Some(CGEventFlags::CGEventFlagShift),
        KeyCode::OPTION | KeyCode::RIGHT_OPTION => Some(CGEventFlags::CGEventFlagAlternate),
        _ => None,
    }
}

fn inject_mouse_button(
    source: CGEventSource,
    button: MouseButton,
    pressed: bool,
    position: CGPoint,
) -> PlatformResult<()> {
    let (event_type, cg_button, button_number) = match button {
        MouseButton::Left => (
            if pressed {
                CGEventType::LeftMouseDown
            } else {
                CGEventType::LeftMouseUp
            },
            CGMouseButton::Left,
            0,
        ),
        MouseButton::Right => (
            if pressed {
                CGEventType::RightMouseDown
            } else {
                CGEventType::RightMouseUp
            },
            CGMouseButton::Right,
            1,
        ),
        MouseButton::Middle => (
            if pressed {
                CGEventType::OtherMouseDown
            } else {
                CGEventType::OtherMouseUp
            },
            CGMouseButton::Center,
            2,
        ),
        MouseButton::Other(number) => (
            if pressed {
                CGEventType::OtherMouseDown
            } else {
                CGEventType::OtherMouseUp
            },
            CGMouseButton::Center,
            macos_other_button_number(number),
        ),
    };

    let event = CGEvent::new_mouse_event(source, event_type, position, cg_button)
        .map_err(|_| accessibility_error())?;
    if matches!(button, MouseButton::Other(_)) {
        event.set_integer_value_field(EventField::MOUSE_EVENT_BUTTON_NUMBER, button_number);
    }
    post_remote_input(&event);
    Ok(())
}

fn accessibility_error() -> PlatformError {
    PlatformError::Unsupported(
        "macOS 输入注入不可用，请在系统设置的隐私与安全性中授予 FreeSync 辅助功能权限".to_owned(),
    )
}

// The shared table also maps physical keys to portable names for handoff.
const MAC_KEYS: &[(u16, &str)] = &[
    (0x00, "a"),
    (0x01, "s"),
    (0x02, "d"),
    (0x03, "f"),
    (0x04, "h"),
    (0x05, "g"),
    (0x06, "z"),
    (0x07, "x"),
    (0x08, "c"),
    (0x09, "v"),
    (0x0B, "b"),
    (0x0C, "q"),
    (0x0D, "w"),
    (0x0E, "e"),
    (0x0F, "r"),
    (0x10, "y"),
    (0x11, "t"),
    (0x12, "1"),
    (0x13, "2"),
    (0x14, "3"),
    (0x15, "4"),
    (0x16, "6"),
    (0x17, "5"),
    (0x18, "="),
    (0x19, "9"),
    (0x1A, "7"),
    (0x1B, "-"),
    (0x1C, "8"),
    (0x1D, "0"),
    (0x1E, "]"),
    (0x1F, "o"),
    (0x20, "u"),
    (0x21, "["),
    (0x22, "i"),
    (0x23, "p"),
    (0x25, "l"),
    (0x26, "j"),
    (0x27, "'"),
    (0x28, "k"),
    (0x29, ";"),
    (0x2A, "\\"),
    (0x2B, ","),
    (0x2C, "/"),
    (0x2D, "n"),
    (0x2E, "m"),
    (0x2F, "."),
    (0x32, "Backtick"),
    (KeyCode::RETURN, "Enter"),
    (KeyCode::TAB, "Tab"),
    (KeyCode::SPACE, "Space"),
    (KeyCode::DELETE, "Backspace"),
    (KeyCode::FORWARD_DELETE, "ForwardDelete"),
    (KeyCode::ESCAPE, "Escape"),
    (KeyCode::COMMAND, "Command"),
    (KeyCode::SHIFT, "Shift"),
    (KeyCode::CAPS_LOCK, "CapsLock"),
    (KeyCode::OPTION, "Alt"),
    (KeyCode::CONTROL, "Control"),
    (KeyCode::RIGHT_COMMAND, "RightCommand"),
    (KeyCode::RIGHT_SHIFT, "RightShift"),
    (KeyCode::RIGHT_OPTION, "RightOption"),
    (KeyCode::RIGHT_CONTROL, "RightControl"),
    (KeyCode::F1, "F1"),
    (KeyCode::F2, "F2"),
    (KeyCode::F3, "F3"),
    (KeyCode::F4, "F4"),
    (KeyCode::F5, "F5"),
    (KeyCode::F6, "F6"),
    (KeyCode::F7, "F7"),
    (KeyCode::F8, "F8"),
    (KeyCode::F9, "F9"),
    (KeyCode::F10, "F10"),
    (KeyCode::F11, "F11"),
    (KeyCode::F12, "F12"),
    (KeyCode::HOME, "Home"),
    (KeyCode::END, "End"),
    (KeyCode::PAGE_UP, "PageUp"),
    (KeyCode::PAGE_DOWN, "PageDown"),
    (KeyCode::LEFT_ARROW, "ArrowLeft"),
    (KeyCode::RIGHT_ARROW, "ArrowRight"),
    (KeyCode::UP_ARROW, "ArrowUp"),
    (KeyCode::DOWN_ARROW, "ArrowDown"),
];

fn mac_key_code(key: &str) -> Option<u16> {
    let normalized = key.trim().to_ascii_lowercase();
    let normalized = normalized
        .strip_prefix("key")
        .or_else(|| normalized.strip_prefix("digit"))
        .unwrap_or(&normalized);

    let normalized = match normalized {
        "`" | "grave" => "backtick",
        "return" => "enter",
        "delete" => "backspace",
        "forward_delete" | "del" => "forwarddelete",
        "esc" => "escape",
        "cmd" | "meta" | "win" => "command",
        "caps_lock" => "capslock",
        "option" => "alt",
        "ctrl" => "control",
        "right_cmd" => "rightcommand",
        "right_shift" => "rightshift",
        "right_alt" => "rightoption",
        "right_ctrl" => "rightcontrol",
        "page_up" => "pageup",
        "page_down" => "pagedown",
        "left" => "arrowleft",
        "right" => "arrowright",
        "up" => "arrowup",
        "down" => "arrowdown",
        other => other,
    };
    MAC_KEYS
        .iter()
        .find_map(|&(code, name)| name.eq_ignore_ascii_case(normalized).then_some(code))
}

pub struct MacClipboardAdapter;

pub struct MacFilesystemAdapter;

impl MacFilesystemAdapter {
    fn transfer_directory() -> PlatformResult<PathBuf> {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| PlatformError::Unsupported("HOME is not available".to_owned()))?;
        Ok(home.join("Downloads").join("FreeSync"))
    }
}

impl FilesystemAdapter for MacFilesystemAdapter {
    fn default_transfer_directory(&self) -> PlatformResult<PathBuf> {
        let path = Self::transfer_directory()?;
        std::fs::create_dir_all(&path).map_err(PlatformError::Io)?;
        Ok(path)
    }

    fn create_directory(&self, path: &Path) -> PlatformResult<()> {
        std::fs::create_dir_all(path).map_err(PlatformError::Io)
    }

    fn write_file(&self, path: &Path, contents: &[u8]) -> PlatformResult<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(PlatformError::Io)?;
        }
        std::fs::write(path, contents).map_err(PlatformError::Io)
    }
}

pub struct MacSystemAdapter;

impl SystemAdapter for MacSystemAdapter {
    fn device_name(&self) -> PlatformResult<String> {
        let output = Command::new("scutil")
            .arg("--get")
            .arg("ComputerName")
            .output()
            .map_err(PlatformError::Io)?;
        if output.status.success() {
            let name = String::from_utf8_lossy(&output.stdout).trim().to_owned();
            if !name.is_empty() {
                return Ok(name);
            }
        }
        let output = Command::new("hostname")
            .output()
            .map_err(PlatformError::Io)?;
        let name = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        if name.is_empty() {
            Err(PlatformError::Unsupported(
                "device name is unavailable".to_owned(),
            ))
        } else {
            Ok(name)
        }
    }

    fn notify(&self, title: &str, body: &str) -> PlatformResult<()> {
        let script = format!(
            "display notification {} with title {}",
            applescript_string(body),
            applescript_string(title)
        );
        let status = Command::new("osascript")
            .arg("-e")
            .arg(script)
            .status()
            .map_err(PlatformError::Io)?;
        if status.success() {
            Ok(())
        } else {
            Err(PlatformError::Unsupported(
                "macOS notification failed".to_owned(),
            ))
        }
    }
}

fn applescript_string(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

#[cfg(test)]
mod tests {
    use super::{
        CGEventFlags, CGEventType, CGMouseButton, LEFT_BUTTON_BIT, OTHER_BUTTON_BIT,
        RIGHT_BUTTON_BIT, handoff_modifiers_clear, mac_key_code, macos_other_button_number,
        mouse_move_event_type,
    };

    #[test]
    fn high_resolution_wheel_motion_accumulates_in_both_directions() {
        for delta in [30, -30] {
            let mut remainder = 0;
            let lines: i32 = (0..4)
                .map(|_| super::scroll_lines(delta, &mut remainder))
                .sum();
            assert_eq!(lines, delta / 30);
            assert_eq!(remainder, 0);
        }
    }

    #[test]
    fn local_modifier_release_cannot_be_owned_by_a_new_handoff() {
        assert!(handoff_modifiers_clear(CGEventFlags::empty()));
        for modifier in [
            CGEventFlags::CGEventFlagCommand,
            CGEventFlags::CGEventFlagShift,
            CGEventFlags::CGEventFlagControl,
            CGEventFlags::CGEventFlagAlternate,
        ] {
            assert!(!handoff_modifiers_clear(modifier));
        }
    }

    #[test]
    fn maps_common_macos_keys() {
        assert_eq!(mac_key_code("A"), Some(0x00));
        assert_eq!(mac_key_code("KeyQ"), Some(0x0C));
        assert_eq!(mac_key_code("Enter"), Some(0x24));
        assert_eq!(mac_key_code("ArrowLeft"), Some(0x7B));
        assert_eq!(mac_key_code("`"), Some(0x32));
        assert_eq!(mac_key_code("Backtick"), Some(0x32));
        assert_eq!(mac_key_code("ForwardDelete"), Some(0x75));
        assert_eq!(mac_key_code("unknown-key"), None);
    }

    #[test]
    fn mouse_move_uses_dragged_event_while_button_held_and_maps_side_buttons() {
        assert!(matches!(
            mouse_move_event_type(0),
            (CGEventType::MouseMoved, CGMouseButton::Left)
        ));
        assert!(matches!(
            mouse_move_event_type(LEFT_BUTTON_BIT),
            (CGEventType::LeftMouseDragged, CGMouseButton::Left)
        ));
        assert!(matches!(
            mouse_move_event_type(RIGHT_BUTTON_BIT),
            (CGEventType::RightMouseDragged, CGMouseButton::Right)
        ));
        assert!(matches!(
            mouse_move_event_type(OTHER_BUTTON_BIT),
            (CGEventType::OtherMouseDragged, CGMouseButton::Center)
        ));
        assert_eq!(macos_other_button_number(1), 3);
        assert_eq!(macos_other_button_number(2), 4);
    }
}
