mod clipboard;
mod error;
mod filesystem;
mod input;
mod mock;
mod native;
mod system;

pub use clipboard::{ClipboardAdapter, ClipboardContent, ClipboardFile};
pub use error::{PlatformError, PlatformResult};
pub use filesystem::FilesystemAdapter;
pub use input::{
    InputAdapter, InputEvent, KeyEvent, MouseButton, MouseButtonEvent, MouseMoveEvent, ScrollEvent,
    ScrollUnit,
};
pub use mock::{MockClipboardAdapter, MockFilesystemAdapter, MockInputAdapter, MockSystemAdapter};
pub use native::NativePlatformServices;
pub use system::SystemAdapter;

use std::sync::Arc;

pub struct PlatformServices {
    pub input: Arc<dyn InputAdapter>,
    pub clipboard: Arc<dyn ClipboardAdapter>,
    pub filesystem: Arc<dyn FilesystemAdapter>,
    pub system: Arc<dyn SystemAdapter>,
}

impl PlatformServices {
    pub fn mock() -> Self {
        Self {
            input: Arc::new(MockInputAdapter::default()),
            clipboard: Arc::new(MockClipboardAdapter::default()),
            filesystem: Arc::new(MockFilesystemAdapter::default()),
            system: Arc::new(MockSystemAdapter::default()),
        }
    }

    /// Build adapters backed by the current operating system where supported.
    /// Platforms without native adapters intentionally fall back to mocks so the
    /// daemon remains usable for development and protocol testing.
    pub fn native() -> Self {
        NativePlatformServices::build()
    }
}
