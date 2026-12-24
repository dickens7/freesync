use std::io::{self, Read, Write};
use std::process::{Child, ChildStdin, Stdio};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::Duration;

use super::{PlatformError, PlatformResult, powershell_command};

// Input is polled at the screen refresh rate. Run it independently of slow clipboard operations
// and compile each helper once. A broken connection is discarded, never replayed: a key-down
// may already have taken effect even if the acknowledgement was lost.
static INPUT: Mutex<Option<Worker>> = Mutex::new(None);
static CLIPBOARD: Mutex<Option<Worker>> = Mutex::new(None);

pub(super) fn input(request: &str) -> PlatformResult<String> {
    request_worker(
        &INPUT,
        concat!(include_str!("Input.cs"), "\n", include_str!("Desktop.cs")),
        request,
        Duration::from_secs(2),
    )
}

pub(super) fn clipboard(request: &str) -> PlatformResult<String> {
    request_worker(
        &CLIPBOARD,
        include_str!("Clipboard.cs"),
        request,
        Duration::from_secs(60),
    )
}

fn request_worker(
    slot: &Mutex<Option<Worker>>,
    source: &str,
    request: &str,
    timeout: Duration,
) -> PlatformResult<String> {
    let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if guard.is_none() {
        *guard = Some(Worker::start(source)?);
    }
    let worker = guard.as_mut().expect("worker was just initialized");
    let result = worker.send(request).and_then(|_| worker.receive(timeout));
    match result {
        Ok(mut reply) if reply.starts_with('=') => {
            reply.remove(0);
            Ok(reply)
        }
        Ok(reply) if reply.starts_with('!') => {
            Err(PlatformError::Unsupported(reply[1..].to_owned()))
        }
        other => {
            *guard = None;
            Err(other.err().unwrap_or_else(|| {
                PlatformError::Unsupported("Invalid Windows helper response".to_owned())
            }))
        }
    }
}

struct Worker {
    child: Child,
    stdin: ChildStdin,
    replies: mpsc::Receiver<io::Result<String>>,
}

impl Worker {
    fn start(source: &str) -> PlatformResult<Self> {
        let script = format!(
            "Add-Type -ReferencedAssemblies System.dll,System.Drawing.dll,System.Windows.Forms.dll -TypeDefinition @'\n{}\n{source}\n'@\n[FreeSyncWorker]::Run()",
            include_str!("Worker.cs"),
        );
        let mut child = powershell_command(&script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        let stdin = child.stdin.take().expect("piped helper stdin");
        let mut stdout = child.stdout.take().expect("piped helper stdout");
        let (sender, replies) = mpsc::sync_channel(1);
        let worker = Self {
            child,
            stdin,
            replies,
        };

        thread::Builder::new()
            .name("freesync-windows-helper-output".to_owned())
            .spawn(move || {
                loop {
                    let result = read_frame(&mut stdout);
                    let failed = result.is_err();
                    if sender.send(result).is_err() || failed {
                        break;
                    }
                }
            })?;
        if worker.receive(Duration::from_secs(10))? != "ready" {
            return Err(PlatformError::Unsupported(
                "Windows helper did not initialize".to_owned(),
            ));
        }
        Ok(worker)
    }

    fn send(&mut self, request: &str) -> PlatformResult<()> {
        let count = i32::try_from(request.len()).map_err(|_| {
            PlatformError::Unsupported("Windows helper request is too long".to_owned())
        })?;
        self.stdin.write_all(&count.to_le_bytes())?;
        self.stdin.write_all(request.as_bytes())?;
        self.stdin.flush()?;
        Ok(())
    }

    fn receive(&self, timeout: Duration) -> PlatformResult<String> {
        let reply = self.replies.recv_timeout(timeout).map_err(|error| {
            PlatformError::Unsupported(format!("Waiting for Windows helper failed: {error}"))
        })?;
        Ok(reply?)
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_frame(reader: &mut impl Read) -> io::Result<String> {
    let mut header = [0; 4];
    reader.read_exact(&mut header)?;
    let len = u64::try_from(i32::from_le_bytes(header)).map_err(|_| {
        io::Error::new(io::ErrorKind::InvalidData, "negative Windows helper length")
    })?;
    let mut reply = String::new();
    let read = reader.take(len).read_to_string(&mut reply)?;
    if read as u64 != len {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "truncated Windows helper response",
        ));
    }
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scroll_injection_builds_signed_native_wheel_events_without_injecting_input() {
        let source = concat!(include_str!("Input.cs"), "\n", include_str!("Desktop.cs"));
        let handler = source.replace(
            "public static string Execute(string request) {",
            r#"
            public static string Execute(string request) {
                string[] p = request.Split(' ');
                INPUT input = Scroll(int.Parse(p[0]), p[1] == "1");
                return input.type + "," + input.U.mi.dwFlags + "," +
                    unchecked((int)input.U.mi.mouseData) + "," + input.U.mi.dwExtraInfo.ToUInt64();
            }
            public static string UnusedExecute(string request) {
        "#,
        );
        let slot = Mutex::new(None);
        for (request, flags, delta) in [("-120 0", 2048, -120), ("30 1", 4096, 30)] {
            assert_eq!(
                request_worker(&slot, &handler, request, Duration::from_secs(2)).unwrap(),
                format!("0,{flags},{delta},{}", 0x4653_5943u64)
            );
        }
    }

    #[test]
    fn primary_screen_helper_returns_native_origin_and_extent_without_injecting_input() {
        let source = concat!(include_str!("Input.cs"), "\n", include_str!("Desktop.cs"));
        let slot = Mutex::new(None);
        let geometry = request_worker(&slot, source, "screen", Duration::from_secs(2)).unwrap();
        let fields: Vec<i64> = geometry.split(',').map(|n| n.parse().unwrap()).collect();
        assert_eq!(fields.len(), 4);
        assert!(fields[2] > 0 && fields[3] > 0);
        assert_eq!((fields[0], fields[1]), (0, 0));
    }

    #[test]
    #[ignore = "requires an accessible interactive Windows input desktop"]
    fn cursor_helper_returns_position_on_interactive_desktop_without_injecting_input() {
        let source = concat!(include_str!("Input.cs"), "\n", include_str!("Desktop.cs"));
        let slot = Mutex::new(None);
        let cursor = request_worker(&slot, source, "cursor", Duration::from_secs(2)).unwrap();
        let fields: Vec<i32> = cursor.split(',').map(|n| n.parse().unwrap()).collect();
        assert_eq!(fields.len(), 2);
    }

    #[test]
    fn native_handoff_helper_compiles_and_releases_for_local_recovery_shortcuts() {
        let hook = include_str!("Handoff.cs")
            .lines()
            .filter(|line| !line.starts_with("using "))
            .collect::<Vec<_>>()
            .join("\n");
        let source = format!(
            "{hook}\n{}\n{}",
            include_str!("Desktop.cs"),
            r#"public static class FreeSyncHandler {
                public static string Execute(string request) {
                    string[] p = request.Split(' ');
                    return FreeSyncHandoff.ShouldRelease(uint.Parse(p[0]), p[1] == "1",
                        p[2] == "1", p[3] == "1", p[4] == "1").ToString();
                }
            }"#
        );
        let slot = Mutex::new(None);
        for request in [
            "27 1 1 0 0",
            "27 1 0 1 0",
            "9 0 1 0 0",
            "115 0 1 0 0",
            "91 0 0 0 0",
            "65 0 0 0 1",
        ] {
            assert_eq!(
                request_worker(&slot, &source, request, Duration::from_secs(2)).unwrap(),
                "True"
            );
        }
        for request in ["27 0 0 0 0", "27 1 0 0 0", "27 0 1 0 0", "86 1 0 0 0"] {
            assert_eq!(
                request_worker(&slot, &source, request, Duration::from_secs(2)).unwrap(),
                "False"
            );
        }
    }

    #[test]
    fn console_token_requires_the_active_local_desktop() {
        let source = concat!(
            include_str!("Desktop.cs"),
            r#"
            public static class FreeSyncHandler {
                public static string Execute(string request) {
                    string[] parts = request.Split(' ');
                    return FreeSyncDesktop.ConsoleToken(uint.Parse(parts[0]), uint.Parse(parts[1]),
                        new IntPtr(int.Parse(parts[2]))).ToString();
                }
            }"#
        );
        let slot = Mutex::new(None);
        let token = |request| {
            request_worker(&slot, source, request, Duration::from_secs(2))
                .unwrap()
                .parse::<u64>()
                .unwrap()
        };
        let local = token("3 3 42");
        assert_ne!(local, 0);
        assert_eq!(token("3 4 42"), 0); // RDP reuses session 3, console moved.
        assert_eq!(token("3 4294967295 42"), 0); // Console detached.
        assert_eq!(token("3 3 0"), 0); // Locked or inactive desktop.
        assert_eq!(token("0 0 42"), 0); // Non-interactive service.
        assert_eq!(token("3 3 42"), local); // Console reattached.
        assert_ne!(token("3 3 43"), local);
    }

    // This checks Windows PowerShell itself, without touching the clipboard or injecting input.
    #[test]
    fn powershell_round_trip_with_binary_stdio() {
        let slot = Mutex::new(None);
        let source = "public static class FreeSyncHandler { public static string Execute(string request) { return request; } }";
        for text in ["T中文🚀\r\n", "FC:\\[图].png\0D:\\it's.txt"] {
            let response = request_worker(&slot, source, text, Duration::from_secs(2)).unwrap();
            assert_eq!(response, text);
        }
    }

    #[test]
    fn reply_frames_preserve_unicode_delimiters_and_line_endings() {
        let replies = ["=T中🚀\r\n文\n", "=FC:\\[图].png\0D:\\it's.txt"];
        let mut bytes = Vec::new();
        for text in replies {
            bytes.extend((text.len() as i32).to_le_bytes());
            bytes.extend(text.as_bytes());
        }
        let mut cursor = bytes.as_slice();
        for text in replies {
            assert_eq!(read_frame(&mut cursor).unwrap(), text);
        }
        assert!(cursor.is_empty());
    }

    #[test]
    fn incomplete_or_invalid_replies_fail() {
        for bytes in [
            &b"\x02\0\0\0x"[..],
            &b"\x01\0\0\0\xff"[..],
            &b"\xff\xff\xff\xff"[..],
        ] {
            assert!(read_frame(&mut &bytes[..]).is_err());
        }
    }
}
