use std::path::{Path, PathBuf};
use std::sync::{Arc, atomic::AtomicBool, mpsc::Receiver};

use freesync_platform::{ClipboardContent, InputEvent, PlatformResult, PlatformServices};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoreStatus {
    pub state: String,
    pub device_name: String,
}

pub struct FreeSyncCore {
    platform: PlatformServices,
    device_name: String,
}

impl FreeSyncCore {
    pub fn new(platform: PlatformServices, configured_device_name: String) -> PlatformResult<Self> {
        let device_name = if configured_device_name.trim().is_empty() {
            platform.system.device_name()?
        } else {
            configured_device_name
        };
        Ok(Self {
            platform,
            device_name,
        })
    }

    pub fn status(&self) -> CoreStatus {
        CoreStatus {
            state: "ready".to_owned(),
            device_name: self.device_name.clone(),
        }
    }

    pub fn platform(&self) -> &PlatformServices {
        &self.platform
    }

    pub fn inject_input(&self, event: InputEvent) -> PlatformResult<()> {
        self.platform.input.inject(event)
    }

    pub fn replay_paste(&self) -> PlatformResult<()> {
        self.platform.input.replay_paste()
    }

    pub fn start_handoff_listener(
        &self,
    ) -> PlatformResult<(Receiver<InputEvent>, Arc<AtomicBool>)> {
        self.platform.input.start_handoff_listener()
    }

    pub fn cursor_position(&self) -> PlatformResult<(i32, i32)> {
        self.platform.input.cursor_position()
    }

    pub fn warp_cursor(&self, x: i32, y: i32) -> PlatformResult<()> {
        self.platform.input.warp_cursor(x, y)
    }

    pub fn screen_bounds(&self) -> PlatformResult<(i32, i32, u32, u32)> {
        self.platform.input.screen_bounds()
    }

    pub fn start_paste_listener(&self) -> PlatformResult<(Receiver<()>, Arc<AtomicBool>)> {
        self.platform.input.start_paste_listener()
    }

    pub fn write_clipboard(&self, content: ClipboardContent) -> PlatformResult<()> {
        self.platform.clipboard.write(content)
    }

    pub fn write_clipboard_image_file(&self, mime_type: &str, path: &Path) -> PlatformResult<()> {
        self.platform.clipboard.write_image_file(mime_type, path)
    }

    pub fn clipboard_revision(&self) -> Option<isize> {
        self.platform.clipboard.revision()
    }

    pub fn read_clipboard(&self) -> PlatformResult<Option<ClipboardContent>> {
        self.platform.clipboard.read()
    }

    pub fn clear_clipboard(&self) -> PlatformResult<()> {
        self.platform.clipboard.clear()
    }

    pub fn default_transfer_directory(&self) -> PlatformResult<PathBuf> {
        self.platform.filesystem.default_transfer_directory()
    }

    pub fn write_received_file(&self, path: &Path, contents: &[u8]) -> PlatformResult<()> {
        self.platform.filesystem.write_file(path, contents)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mock_core_starts_ready() {
        let core = FreeSyncCore::new(PlatformServices::mock(), String::new()).unwrap();
        assert_eq!(
            core.status(),
            CoreStatus {
                state: "ready".to_owned(),
                device_name: "Mock FreeSync Device".to_owned(),
            }
        );
    }
}
