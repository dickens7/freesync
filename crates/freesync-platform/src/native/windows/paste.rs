use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver},
};
use std::thread;
use std::time::Duration;

use super::{PlatformError, PlatformResult, powershell_command};

pub(super) fn start() -> PlatformResult<(Receiver<()>, Arc<AtomicBool>)> {
    start_hook(include_str!("Paste.cs"), "FreeSyncPasteHook", |line| {
        (line == "paste").then_some(())
    })
}

pub(super) fn start_hook<T: Send + 'static>(
    source: &str,
    class: &str,
    parse: fn(&str) -> Option<T>,
) -> PlatformResult<(Receiver<T>, Arc<AtomicBool>)> {
    let desktop = include_str!("Desktop.cs");
    let script = format!("Add-Type -TypeDefinition @'\n{source}\n{desktop}\n'@\n[{class}]::Run()");
    let mut child = powershell_command(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().expect("piped hook stdout");
    let mut stdin = child.stdin.take().expect("piped hook stdin");
    let child = Arc::new(Mutex::new(child));
    let (sender, receiver) = mpsc::sync_channel(128);
    let enabled = Arc::new(AtomicBool::new(false));
    let owner = Arc::downgrade(&enabled);
    let control = Arc::downgrade(&enabled);

    // Dropping the last owner closes stdin. The child exits and releases its Win32 hook,
    // even when there is no further keyboard activity or the daemon exits unexpectedly.
    thread::Builder::new()
        .name("freesync-windows-hook-control".to_owned())
        .spawn(move || {
            let mut previous = false;
            while let Some(enabled) = control.upgrade() {
                let current = enabled.load(Ordering::Relaxed);
                drop(enabled);
                if previous != current {
                    if stdin.write_all(&[u8::from(current)]).is_err() {
                        break;
                    }
                    previous = current;
                }
                thread::sleep(Duration::from_millis(10));
            }
        })?;
    let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
    let listener_child = Arc::clone(&child);
    thread::Builder::new()
        .name("freesync-windows-hook-listener".to_owned())
        .spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                match line.trim() {
                    "ready" => {
                        let _ = ready_sender.send(());
                    }
                    line => {
                        let Some(enabled) = owner.upgrade() else {
                            break;
                        };
                        if line == "released" {
                            enabled.store(false, Ordering::Release);
                            continue;
                        }
                        if enabled.load(Ordering::Acquire)
                            && let Some(event) = parse(line)
                            && sender.try_send(event).is_err()
                        {
                            enabled.store(false, Ordering::Release);
                            break;
                        }
                    }
                }
            }
            if let Some(enabled) = owner.upgrade() {
                enabled.store(false, Ordering::Release);
            }
            let mut child = listener_child.lock().expect("paste child mutex poisoned");
            let _ = child.kill();
            let _ = child.wait();
        })?;
    match ready_receiver.recv_timeout(Duration::from_secs(10)) {
        Ok(()) => Ok((receiver, enabled)),
        Err(error) => {
            let _ = child.lock().expect("paste child mutex poisoned").kill();
            Err(PlatformError::Unsupported(format!(
                "Windows low-level keyboard hook startup failed: {error}"
            )))
        }
    }
}
