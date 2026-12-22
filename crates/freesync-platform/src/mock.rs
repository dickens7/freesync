use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use crate::{
    ClipboardAdapter, ClipboardContent, FilesystemAdapter, InputAdapter, InputEvent,
    PlatformResult, SystemAdapter,
};

#[derive(Default)]
pub struct MockInputAdapter {
    events: Mutex<Vec<InputEvent>>,
}

impl MockInputAdapter {
    pub fn events(&self) -> Vec<InputEvent> {
        self.events
            .lock()
            .expect("mock input mutex poisoned")
            .clone()
    }
}

impl InputAdapter for MockInputAdapter {
    fn inject(&self, event: InputEvent) -> PlatformResult<()> {
        self.events
            .lock()
            .expect("mock input mutex poisoned")
            .push(event);
        Ok(())
    }
}

#[derive(Default)]
pub struct MockClipboardAdapter {
    content: Mutex<Option<ClipboardContent>>,
}

impl ClipboardAdapter for MockClipboardAdapter {
    fn read(&self) -> PlatformResult<Option<ClipboardContent>> {
        Ok(self
            .content
            .lock()
            .expect("mock clipboard mutex poisoned")
            .clone())
    }

    fn write(&self, content: ClipboardContent) -> PlatformResult<()> {
        *self.content.lock().expect("mock clipboard mutex poisoned") = Some(content);
        Ok(())
    }

    fn clear(&self) -> PlatformResult<()> {
        *self.content.lock().expect("mock clipboard mutex poisoned") = None;
        Ok(())
    }
}

pub struct MockFilesystemAdapter {
    root: PathBuf,
}

impl Default for MockFilesystemAdapter {
    fn default() -> Self {
        Self::new(std::env::temp_dir().join(format!("freesync-mock-{}", std::process::id())))
    }
}

impl MockFilesystemAdapter {
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }
}

impl FilesystemAdapter for MockFilesystemAdapter {
    fn default_transfer_directory(&self) -> PlatformResult<PathBuf> {
        let path = self.root.join("transfers");
        fs::create_dir_all(&path)?;
        Ok(path)
    }

    fn create_directory(&self, path: &Path) -> PlatformResult<()> {
        fs::create_dir_all(path)?;
        Ok(())
    }

    fn write_file(&self, path: &Path, contents: &[u8]) -> PlatformResult<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, contents)?;
        Ok(())
    }
}

#[derive(Default)]
pub struct MockSystemAdapter {
    notifications: Mutex<Vec<(String, String)>>,
}

impl MockSystemAdapter {
    pub fn notifications(&self) -> Vec<(String, String)> {
        self.notifications
            .lock()
            .expect("mock system mutex poisoned")
            .clone()
    }
}

impl SystemAdapter for MockSystemAdapter {
    fn device_name(&self) -> PlatformResult<String> {
        Ok("Mock FreeSync Device".to_owned())
    }

    fn notify(&self, title: &str, body: &str) -> PlatformResult<()> {
        self.notifications
            .lock()
            .expect("mock system mutex poisoned")
            .push((title.to_owned(), body.to_owned()));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{KeyEvent, MouseMoveEvent};

    #[test]
    fn mock_input_records_events() {
        let input = MockInputAdapter::default();
        input
            .inject(InputEvent::Key(KeyEvent {
                key: "A".to_owned(),
                pressed: true,
            }))
            .unwrap();
        input
            .inject(InputEvent::MouseMove(MouseMoveEvent { x: 10, y: 20 }))
            .unwrap();

        assert_eq!(input.events().len(), 2);
    }

    #[test]
    fn mock_clipboard_round_trips_text() {
        let clipboard = MockClipboardAdapter::default();
        clipboard
            .write(ClipboardContent::Text("hello".to_owned()))
            .unwrap();
        assert_eq!(
            clipboard.read().unwrap(),
            Some(ClipboardContent::Text("hello".to_owned()))
        );
        clipboard.clear().unwrap();
        assert_eq!(clipboard.read().unwrap(), None);
    }

    #[test]
    fn mock_system_records_notifications() {
        let system = MockSystemAdapter::default();
        system.notify("Title", "Body").unwrap();
        assert_eq!(
            system.notifications(),
            vec![("Title".into(), "Body".into())]
        );
    }
}
