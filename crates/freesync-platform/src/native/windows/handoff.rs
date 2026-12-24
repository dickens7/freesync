use crate::{InputEvent, KeyEvent, MouseButton, MouseButtonEvent, PlatformResult};
use std::sync::{Arc, atomic::AtomicBool, mpsc::Receiver};

pub(super) fn start() -> PlatformResult<(Receiver<InputEvent>, Arc<AtomicBool>)> {
    super::paste::start_hook(include_str!("Handoff.cs"), "FreeSyncHandoff", parse)
}

fn parse(line: &str) -> Option<InputEvent> {
    if let Some(deltas) = line.strip_prefix("scroll ") {
        let (x, y) = deltas.split_once(' ')?;
        return Some(InputEvent::Scroll(crate::ScrollEvent {
            delta_x: x.parse().ok()?,
            delta_y: y.parse().ok()?,
            unit: crate::ScrollUnit::Wheel,
        }));
    }
    let (code, down) = line.split_once(' ')?;
    let pressed = match down {
        "1" => true,
        "0" => false,
        _ => return None,
    };
    let code = code.parse::<u16>().ok()?;
    let button = match code {
        1 => Some(MouseButton::Left),
        2 => Some(MouseButton::Right),
        4 => Some(MouseButton::Middle),
        5 | 6 => Some(MouseButton::Other((code - 4) as u8)),
        _ => None,
    };
    if let Some(button) = button {
        return Some(InputEvent::MouseButton(MouseButtonEvent {
            button,
            pressed,
        }));
    }
    let key = match code {
        0x30..=0x39 | 0x41..=0x5a => (code as u8 as char).to_ascii_lowercase().to_string(),
        0x70..=0x7b => format!("F{}", code - 0x6f),
        other => match other {
            8 => "Backspace",
            9 => "Tab",
            13 => "Enter",
            16 | 160 | 161 => "Shift",
            17 | 162 | 163 => "Control",
            18 | 164 | 165 => "Alt",
            27 => "Escape",
            32 => "Space",
            33 => "PageUp",
            34 => "PageDown",
            35 => "End",
            36 => "Home",
            37 => "ArrowLeft",
            38 => "ArrowUp",
            39 => "ArrowRight",
            40 => "ArrowDown",
            186 => ";",
            187 => "=",
            188 => ",",
            189 => "-",
            190 => ".",
            191 => "/",
            192 => "`",
            219 => "[",
            220 => "\\",
            221 => "]",
            222 => "'",
            _ => return None,
        }
        .to_owned(),
    };
    Some(InputEvent::Key(KeyEvent { key, pressed }))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wheel_capture_keeps_signed_high_resolution_deltas_for_both_axes() {
        for (line, x, y) in [("scroll 0 -120", 0, -120), ("scroll 30 0", 30, 0)] {
            assert_eq!(
                parse(line),
                Some(InputEvent::Scroll(crate::ScrollEvent {
                    delta_x: x,
                    delta_y: y,
                    unit: crate::ScrollUnit::Wheel
                }))
            );
        }
        assert!(parse("scroll invalid 120").is_none());
        assert!(parse("scroll 0").is_none());
    }

    #[test]
    fn decode_supported_handoff_events() {
        for key in 0..=255 {
            if let Some(InputEvent::Key(event)) = parse(&format!("{key} 1")) {
                assert!(super::super::windows_virtual_key(&event.key).is_some());
            }
        }
        assert_eq!(
            parse("1 0"),
            Some(InputEvent::MouseButton(MouseButtonEvent {
                button: MouseButton::Left,
                pressed: false
            }))
        );
        assert!(parse("65 invalid").is_none());
    }
}
