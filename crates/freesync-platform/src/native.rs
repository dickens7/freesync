#[cfg(any(target_os = "macos", target_os = "windows"))]
use std::sync::Arc;

use crate::PlatformServices;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "windows")]
mod windows;

/// Factory for platform-backed services. Keeping construction in one place
/// makes the daemon easy to run with mocks in tests and on unsupported hosts.
pub struct NativePlatformServices;

impl NativePlatformServices {
    /// NSWorkspace caches the frontmost application until the main run loop
    /// dispatches workspace notifications. Tokio alone does not drive it.
    #[cfg(target_os = "macos")]
    pub fn poll_desktop_events() {
        use core_foundation::{base::TCFType, runloop::CFRunLoop, string::CFString};
        objc2::rc::autoreleasepool(|_| {
            let _ = objc2_app_kit::NSWorkspace::sharedWorkspace();
            let mode = CFString::new("kCFRunLoopDefaultMode");
            CFRunLoop::run_in_mode(mode.as_concrete_TypeRef(), std::time::Duration::ZERO, false);
        });
    }

    pub fn build() -> PlatformServices {
        #[cfg(target_os = "macos")]
        {
            PlatformServices {
                input: Arc::new(macos::MacInputAdapter::default()),
                clipboard: Arc::new(macos::MacClipboardAdapter),
                filesystem: Arc::new(macos::MacFilesystemAdapter),
                system: Arc::new(macos::MacSystemAdapter),
            }
        }

        #[cfg(target_os = "windows")]
        {
            PlatformServices {
                input: Arc::new(windows::WindowsInputAdapter),
                clipboard: Arc::new(windows::WindowsClipboardAdapter),
                filesystem: Arc::new(windows::WindowsFilesystemAdapter),
                system: Arc::new(windows::WindowsSystemAdapter),
            }
        }

        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            PlatformServices::mock()
        }
    }
}
