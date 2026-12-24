//! Windows native adapters. Keyboard hooks and the two STA workers use embedded
//! .NET Framework helpers so the Rust workspace can retain its unsafe-code ban.

mod handoff;
mod paste;
mod worker;

use std::fs::create_dir_all;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc::Receiver,
};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::{
    ClipboardAdapter, ClipboardContent, ClipboardFile, FilesystemAdapter, InputAdapter, InputEvent,
    MouseButton, PlatformError, PlatformResult, SystemAdapter,
};

const POWERSHELL: &str = "powershell.exe";
const CREATE_NO_WINDOW: u32 = 0x08000000;

#[derive(Default)]
pub struct WindowsInputAdapter;

fn desktop_token(request: &str) -> PlatformResult<Option<u64>> {
    let token = worker::input(request)?
        .trim()
        .parse::<u64>()
        .map_err(|_| PlatformError::Unsupported("Invalid Windows desktop response".to_owned()))?;
    Ok((token != 0).then_some(token))
}

impl InputAdapter for WindowsInputAdapter {
    fn handoff_context(&self) -> PlatformResult<Option<u64>> {
        desktop_token("context")
    }

    fn can_start_handoff(&self) -> bool {
        matches!(desktop_token("can-handoff"), Ok(Some(1)))
    }

    fn paste_target(&self) -> Option<u64> {
        desktop_token("paste-target").ok().flatten()
    }

    fn inject(&self, event: InputEvent) -> PlatformResult<()> {
        let request = match event {
            InputEvent::Key(event) => {
                let Some(vk) = windows_virtual_key(&event.key) else {
                    return Err(PlatformError::Unsupported(format!(
                        "Windows key is not mapped: {}",
                        event.key
                    )));
                };
                format!("key {vk} {}", u8::from(event.pressed))
            }
            InputEvent::MouseMove(event) => return self.warp_cursor(event.x, event.y),
            InputEvent::MouseButton(event) => {
                let (down, data) = match event.button {
                    MouseButton::Left => (if event.pressed { 0x0002 } else { 0x0004 }, 0),
                    MouseButton::Right => (if event.pressed { 0x0008 } else { 0x0010 }, 0),
                    MouseButton::Middle => (if event.pressed { 0x0020 } else { 0x0040 }, 0),
                    MouseButton::Other(button) => {
                        let flag = if event.pressed { 0x0080 } else { 0x0100 };
                        (flag, u32::from(button))
                    }
                };
                format!("button {down} {data}")
            }
            InputEvent::Scroll(event) => {
                let scale = match event.unit {
                    crate::ScrollUnit::Wheel => 1,
                    // Preserve precision as fractional WHEEL_DELTA values.
                    // Forty logical pixels correspond to one wheel step.
                    crate::ScrollUnit::Pixels => 3,
                };
                format!(
                    "scroll {} {}",
                    event.delta_x.saturating_mul(scale),
                    event.delta_y.saturating_mul(scale)
                )
            }
        };
        worker::input(&request).map(|_| ())
    }

    fn cursor_position(&self) -> PlatformResult<(i32, i32)> {
        let text = worker::input("cursor")?;
        let Some((x, y)) = text.trim().split_once(',') else {
            return Err(PlatformError::Unsupported(
                "Windows cursor position is unavailable".to_owned(),
            ));
        };
        let x = x
            .trim()
            .parse()
            .map_err(|_| PlatformError::Unsupported("Windows cursor X is invalid".to_owned()))?;
        let y = y
            .trim()
            .parse()
            .map_err(|_| PlatformError::Unsupported("Windows cursor Y is invalid".to_owned()))?;
        Ok((x, y))
    }

    fn warp_cursor(&self, x: i32, y: i32) -> PlatformResult<()> {
        worker::input(&format!("move {x} {y}")).map(|_| ())
    }

    fn screen_bounds(&self) -> PlatformResult<(i32, i32, u32, u32)> {
        let text = worker::input("screen")?;
        let parts: Vec<_> = text.trim().split(',').collect();
        let [x, y, width, height] = parts.as_slice() else {
            return Err(PlatformError::Unsupported(
                "Windows screen bounds are unavailable".to_owned(),
            ));
        };
        let x = x.trim().parse().map_err(|_| {
            PlatformError::Unsupported("Windows screen X origin is invalid".to_owned())
        })?;
        let y = y.trim().parse().map_err(|_| {
            PlatformError::Unsupported("Windows screen Y origin is invalid".to_owned())
        })?;
        let width = width.trim().parse().map_err(|_| {
            PlatformError::Unsupported("Windows screen width is invalid".to_owned())
        })?;
        let height = height.trim().parse().map_err(|_| {
            PlatformError::Unsupported("Windows screen height is invalid".to_owned())
        })?;
        Ok((x, y, width, height))
    }

    fn replay_paste(&self) -> PlatformResult<()> {
        worker::input("paste").map(|_| ())
    }

    fn start_handoff_listener(&self) -> PlatformResult<(Receiver<InputEvent>, Arc<AtomicBool>)> {
        handoff::start()
    }

    fn start_paste_listener(&self) -> PlatformResult<(Receiver<()>, Arc<AtomicBool>)> {
        paste::start()
    }
}

pub struct WindowsClipboardAdapter;

impl ClipboardAdapter for WindowsClipboardAdapter {
    fn revision(&self) -> Option<isize> {
        worker::clipboard("S")
            .ok()?
            .parse()
            .ok()
            .filter(|&rev| rev != 0)
    }

    fn read(&self) -> PlatformResult<Option<ClipboardContent>> {
        let path = temporary_image_path("image/png")?;
        match worker::clipboard(&format!("R{}", path.display())) {
            Ok(reply) if reply == "I" => match std::fs::metadata(&path) {
                Ok(meta) if meta.len() > 0 => Ok(Some(ClipboardContent::ImageFile {
                    mime_type: "image/png".to_owned(),
                    size: meta.len(),
                    path,
                })),
                Ok(_) => {
                    let _ = std::fs::remove_file(&path);
                    Ok(None)
                }
                Err(error) => {
                    let _ = std::fs::remove_file(&path);
                    Err(error.into())
                }
            },
            Ok(reply) if reply.starts_with('F') => Ok(read_file_clipboard(&reply[1..])),
            Ok(mut reply) if reply.starts_with('T') => {
                reply.remove(0);
                Ok(Some(ClipboardContent::Text(reply)))
            }
            Ok(reply) if reply.is_empty() => Ok(None),
            Ok(_) => Err(PlatformError::Unsupported(
                "Invalid Windows clipboard response".to_owned(),
            )),
            Err(error) => {
                let _ = std::fs::remove_file(&path);
                Err(error)
            }
        }
    }

    fn write(&self, content: ClipboardContent) -> PlatformResult<()> {
        match content {
            ClipboardContent::Text(text) => worker::clipboard(&format!("T{text}")).map(|_| ()),
            ClipboardContent::Image { mime_type, data } => {
                let path = temporary_image_path(&mime_type)?;
                std::fs::write(&path, data).map_err(PlatformError::Io)?;
                let result = self.write_image_file(&mime_type, &path);
                let _ = std::fs::remove_file(path);
                result
            }
            ClipboardContent::ImageFile {
                mime_type, path, ..
            } => self.write_image_file(&mime_type, &path),
            ClipboardContent::Files(files) => write_file_clipboard(&files),
        }
    }

    fn write_image_file(&self, _mime_type: &str, path: &Path) -> PlatformResult<()> {
        worker::clipboard(&format!("I{}", path.display())).map(|_| ())
    }

    fn clear(&self) -> PlatformResult<()> {
        worker::clipboard("T").map(|_| ())
    }
}

pub struct WindowsFilesystemAdapter;

impl FilesystemAdapter for WindowsFilesystemAdapter {
    fn default_transfer_directory(&self) -> PlatformResult<PathBuf> {
        let root = std::env::var_os("USERPROFILE")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("TEMP").map(PathBuf::from))
            .ok_or_else(|| PlatformError::Unsupported("USERPROFILE is not available".to_owned()))?;
        let path = root.join("Downloads").join("FreeSync");
        create_dir_all(&path).map_err(PlatformError::Io)?;
        Ok(path)
    }

    fn create_directory(&self, path: &Path) -> PlatformResult<()> {
        create_dir_all(path).map_err(PlatformError::Io)
    }

    fn write_file(&self, path: &Path, contents: &[u8]) -> PlatformResult<()> {
        if let Some(parent) = path.parent() {
            create_dir_all(parent).map_err(PlatformError::Io)?;
        }
        std::fs::write(path, contents).map_err(PlatformError::Io)
    }
}

pub struct WindowsSystemAdapter;

impl SystemAdapter for WindowsSystemAdapter {
    fn device_name(&self) -> PlatformResult<String> {
        std::env::var("COMPUTERNAME")
            .or_else(|_| std::env::var("HOSTNAME"))
            .map(|name| name.trim().to_owned())
            .map_err(|_| {
                PlatformError::Unsupported("Windows device name is unavailable".to_owned())
            })
    }

    fn notify(&self, title: &str, body: &str) -> PlatformResult<()> {
        const SCRIPT: &str = r#"
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
$icon = New-Object System.Windows.Forms.NotifyIcon
$icon.Icon = [System.Drawing.SystemIcons]::Information
$icon.BalloonTipTitle = [string]$env:FREESYNC_NOTIFY_TITLE
$icon.BalloonTipText = [string]$env:FREESYNC_NOTIFY_BODY
$icon.Visible = $true
$icon.ShowBalloonTip(4000)
Start-Sleep -Milliseconds 4500
$icon.Dispose()
"#;
        let mut command = powershell_command(SCRIPT);
        command
            .env("FREESYNC_NOTIFY_TITLE", title)
            .env("FREESYNC_NOTIFY_BODY", body)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command.spawn().map(|_| ()).map_err(PlatformError::Io)
    }
}

fn powershell_command(script: &str) -> Command {
    let mut command = Command::new(POWERSHELL);
    command.creation_flags(CREATE_NO_WINDOW);
    command.args([
        "-NoProfile",
        "-NonInteractive",
        "-STA",
        "-ExecutionPolicy",
        "Bypass",
        "-Command",
        &format!("$ErrorActionPreference = 'Stop'\n{script}"),
    ]);
    command
}

static TEMP_IMAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn temporary_image_path(mime_type: &str) -> PlatformResult<PathBuf> {
    let directory = std::env::temp_dir()
        .join("FreeSync")
        .join("clipboard-images");
    create_dir_all(&directory).map_err(PlatformError::Io)?;
    let extension = if mime_type.eq_ignore_ascii_case("image/tiff") {
        "tiff"
    } else {
        "png"
    };
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| PlatformError::Unsupported(error.to_string()))?
        .as_nanos();
    let seq = TEMP_IMAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    Ok(directory.join(format!(
        "image-{}-{nonce}-{seq}.{extension}",
        std::process::id()
    )))
}

fn read_file_clipboard(paths: &str) -> Option<ClipboardContent> {
    let mut files = Vec::new();
    for raw in paths.split('\0') {
        let path = PathBuf::from(raw);
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        files.push(ClipboardFile {
            name: path
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("未命名文件")
                .to_owned(),
            size: if metadata.is_file() {
                metadata.len()
            } else {
                0
            },
            path,
        });
    }
    (!files.is_empty()).then_some(ClipboardContent::Files(files))
}

fn write_file_clipboard(files: &[ClipboardFile]) -> PlatformResult<()> {
    if files.is_empty() {
        return Err(PlatformError::Unsupported(
            "Windows file clipboard cannot be empty".to_owned(),
        ));
    }
    let mut command = String::from("F");
    for (index, file) in files.iter().enumerate() {
        let path = file
            .path
            .to_str()
            .filter(|value| !value.is_empty() && !value.contains('\0'))
            .ok_or_else(|| {
                PlatformError::Unsupported("Invalid Windows clipboard path".to_owned())
            })?;
        if index != 0 {
            command.push('\0');
        }
        command.push_str(path);
    }
    worker::clipboard(&command).map(|_| ())
}

fn windows_virtual_key(key: &str) -> Option<u16> {
    let normalized = key.trim().to_ascii_lowercase();
    let normalized = normalized
        .strip_prefix("key")
        .or_else(|| normalized.strip_prefix("digit"))
        .unwrap_or(&normalized);
    let code = if normalized.len() == 1 && normalized.as_bytes()[0].is_ascii_lowercase() {
        normalized.as_bytes()[0] as u16 - b'a' as u16 + 0x41
    } else if normalized.len() == 1 && normalized.as_bytes()[0].is_ascii_digit() {
        normalized.as_bytes()[0] as u16 - b'0' as u16 + 0x30
    } else {
        match normalized {
            "return" | "enter" => 0x0D,
            "escape" | "esc" => 0x1B,
            "backspace" | "delete" => 0x08,
            "tab" => 0x09,
            "space" => 0x20,
            "shift" => 0x10,
            "control" | "ctrl" => 0x11,
            "alt" | "option" => 0x12,
            "command" | "cmd" | "meta" | "win" => 0x5B,
            "left" | "arrowleft" => 0x25,
            "up" | "arrowup" => 0x26,
            "right" | "arrowright" => 0x27,
            "down" | "arrowdown" => 0x28,
            "home" => 0x24,
            "end" => 0x23,
            "pageup" | "page_up" => 0x21,
            "pagedown" | "page_down" => 0x22,
            "capslock" | "caps_lock" => 0x14,
            "rightcommand" | "right_cmd" => 0x5C,
            "rightshift" | "right_shift" => 0xA1,
            "rightcontrol" | "right_ctrl" => 0xA3,
            "rightoption" | "right_alt" => 0xA5,
            ";" => 0xBA,
            "=" => 0xBB,
            "," => 0xBC,
            "-" => 0xBD,
            "." => 0xBE,
            "/" => 0xBF,
            "`" | "backtick" | "grave" => 0xC0,
            "[" => 0xDB,
            "\\" => 0xDC,
            "]" => 0xDD,
            "'" => 0xDE,
            "f1" => 0x70,
            "f2" => 0x71,
            "f3" => 0x72,
            "f4" => 0x73,
            "f5" => 0x74,
            "f6" => 0x75,
            "f7" => 0x76,
            "f8" => 0x77,
            "f9" => 0x78,
            "f10" => 0x79,
            "f11" => 0x7A,
            "f12" => 0x7B,
            _ => return None,
        }
    };
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_queries_run_without_injecting_input() {
        let console = WindowsInputAdapter.handoff_context().unwrap();
        let target = desktop_token("paste-target").unwrap();
        eprintln!(
            "local console: {}, foreground window: {}",
            console.is_some(),
            target.is_some()
        );
    }

    #[test]
    fn maps_modifiers_and_mac_punctuation() {
        for (key, vk) in [
            ("Ctrl", 0x11),
            ("Control", 0x11),
            ("KeyV", 0x56),
            ("RightControl", 0xA3),
            (";", 0xBA),
            ("=", 0xBB),
            (",", 0xBC),
            ("-", 0xBD),
            (".", 0xBE),
            ("/", 0xBF),
            ("backtick", 0xC0),
            ("[", 0xDB),
            ("\\", 0xDC),
            ("]", 0xDD),
            ("'", 0xDE),
        ] {
            assert_eq!(windows_virtual_key(key), Some(vk), "{key}");
        }
        assert_eq!(windows_virtual_key("other"), None);
    }

    #[test]
    fn file_drop_list_preserves_literal_unicode_paths() {
        let directory = temporary_image_path("image/png")
            .unwrap()
            .with_extension("test");
        std::fs::create_dir(&directory).unwrap();
        let first = directory.join("测试 [1] $'🚀.png");
        let second = directory.join("图 二.png");
        std::fs::write(&first, [1]).unwrap();
        std::fs::write(&second, [1, 2]).unwrap();
        let paths = format!("{}\0{}", first.display(), second.display());
        let content = read_file_clipboard(&paths);
        std::fs::remove_dir_all(directory).unwrap();
        let Some(ClipboardContent::Files(files)) = content else {
            panic!("expected a file list")
        };
        assert_eq!(files.len(), 2);
        assert_eq!(files[0].path, first);
        assert_eq!(files[0].size, 1);
        assert_eq!(files[1].path, second);
        assert_eq!(files[1].size, 2);
    }
}
