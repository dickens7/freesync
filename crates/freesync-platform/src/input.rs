use crate::PlatformResult;
use std::sync::{Arc, atomic::AtomicBool, mpsc::Receiver};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InputEvent {
    Key(KeyEvent),
    MouseMove(MouseMoveEvent),
    MouseButton(MouseButtonEvent),
    Scroll(ScrollEvent),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollEvent {
    /// Positive X scrolls right and positive Y up.
    pub delta_x: i32,
    pub delta_y: i32,
    pub unit: ScrollUnit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScrollUnit {
    /// 120 units per wheel step, including fractional high-resolution deltas.
    Wheel,
    /// Logical pixels from continuous scrolling devices.
    Pixels,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyEvent {
    pub key: String,
    pub pressed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseMoveEvent {
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MouseButtonEvent {
    pub button: MouseButton,
    pub pressed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Other(u8),
}

pub trait InputAdapter: Send + Sync {
    fn inject(&self, event: InputEvent) -> PlatformResult<()>;

    /// None suspends source-side capture on an inactive or remote desktop.
    /// A change of context must end an existing handoff before any more input.
    fn handoff_context(&self) -> PlatformResult<Option<u64>> {
        Ok(Some(0))
    }

    /// A modifier already held locally must also be released locally.
    fn can_start_handoff(&self) -> bool {
        true
    }

    /// Opaque identity of the foreground paste destination, if we can verify it.
    fn paste_target(&self) -> Option<u64> {
        Some(0)
    }

    /// Replays only a locally requested, completed paste. Native backends
    /// mark the replay so it cannot start a second clipboard transfer.
    fn replay_paste(&self) -> PlatformResult<()> {
        for (key, pressed) in [
            ("Control", true),
            ("v", true),
            ("v", false),
            ("Control", false),
        ] {
            self.inject(InputEvent::Key(KeyEvent {
                key: key.to_owned(),
                pressed,
            }))?;
        }
        Ok(())
    }

    /// The listener starts disabled and may only forward events while an
    /// authenticated edge handoff is active. Losing the listener fails open.
    fn start_handoff_listener(&self) -> PlatformResult<(Receiver<InputEvent>, Arc<AtomicBool>)> {
        Err(crate::PlatformError::Unsupported(
            "edge input capture is unavailable on this platform".to_owned(),
        ))
    }

    fn cursor_position(&self) -> PlatformResult<(i32, i32)> {
        Err(crate::PlatformError::Unsupported(
            "cursor position capture is unavailable on this platform".to_owned(),
        ))
    }

    fn warp_cursor(&self, _x: i32, _y: i32) -> PlatformResult<()> {
        Err(crate::PlatformError::Unsupported(
            "cursor warping is unavailable on this platform".to_owned(),
        ))
    }

    /// Primary display bounds in the same native coordinate units and origin
    /// used by cursor_position and warp_cursor. These may be points or pixels.
    fn screen_bounds(&self) -> PlatformResult<(i32, i32, u32, u32)> {
        Err(crate::PlatformError::Unsupported(
            "screen bounds are unavailable on this platform".to_owned(),
        ))
    }

    fn start_paste_listener(&self) -> PlatformResult<(Receiver<()>, Arc<AtomicBool>)> {
        Err(crate::PlatformError::Unsupported(
            "paste listener is unavailable on this platform".to_owned(),
        ))
    }
}
