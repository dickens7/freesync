//! Starts only the daemon distributed alongside this UI. Startup is explicit,
//! bounded, and verified through authenticated IPC before success is returned.
use std::fs::{self, File, OpenOptions};
use std::io;
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use super::{Endpoint, IpcClient, endpoint_path, read_endpoint, remove_endpoint, write_endpoint};

const STARTUP_LIMIT: Duration = Duration::from_secs(12);

// A fork can briefly retain another test's locked file until exec closes it.
// Isolate process-spawn tests from the lease test's immediate reacquire check.
#[cfg(test)]
static PROCESS_SPAWN_AND_LEASE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

pub fn connect_or_start(client_name: &str) -> io::Result<IpcClient> {
    let deadline = Instant::now() + STARTUP_LIMIT;
    if let Some(client) = probe(client_name, deadline)? {
        return Ok(client);
    }
    if Instant::now() >= deadline {
        return Err(startup_timeout(None));
    }
    let log_path = launch_daemon()?;
    loop {
        if Instant::now() >= deadline {
            return Err(startup_timeout(Some(&log_path)));
        }
        if let Some(client) = probe(client_name, deadline)? {
            return Ok(client);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        std::thread::sleep(remaining.min(Duration::from_millis(100)));
    }
}

pub fn ensure_daemon_running() -> io::Result<()> {
    connect_or_start("freesync-startup").map(drop)
}

fn startup_timeout(log_path: Option<&Path>) -> io::Error {
    let detail = log_path.map_or_else(
        || "请检查现有后台服务是否无响应".to_owned(),
        |path| format!("请检查端口占用及启动日志 {}", path.display()),
    );
    io::Error::new(
        io::ErrorKind::TimedOut,
        format!("后台服务未能在 12 秒内就绪。{detail}"),
    )
}

fn probe(client_name: &str, deadline: Instant) -> io::Result<Option<IpcClient>> {
    let endpoint = match read_endpoint() {
        Ok(endpoint) => endpoint,
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => return Err(error),
        Err(_) => return Ok(None),
    };
    probe_endpoint(&endpoint, client_name, deadline)
}

fn incompatible(error: impl std::fmt::Display) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "检测到旧版或不兼容的 FreeSync 后台服务。请先退出旧版后台，再从完整安装包启动。{error}"
        ),
    )
}

fn probe_endpoint(
    endpoint: &Endpoint,
    client_name: &str,
    deadline: Instant,
) -> io::Result<Option<IpcClient>> {
    if !endpoint.address.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing non-loopback IPC endpoint",
        ));
    }
    if endpoint.protocol_version != super::PROTOCOL_VERSION {
        // A stale endpoint from an older installation can be replaced by a new
        // lease owner. A reachable older daemon needs an explicit upgrade.
        let timeout = super::remaining_timeout(Some(deadline), Duration::from_secs(2))?;
        return match TcpStream::connect_timeout(&endpoint.address, timeout) {
            Ok(_) => Err(incompatible("IPC 协议版本不一致")),
            Err(_) => Ok(None),
        };
    }
    let mut client = match IpcClient::connect_endpoint(endpoint, client_name, Some(deadline)) {
        Ok(client) => client,
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::InvalidData
            ) =>
        {
            return Err(error);
        }
        Err(_) => return Ok(None),
    };
    if let Err(error) = client.get_runtime_info() {
        return Err(
            if matches!(
                error.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!("后台服务已响应，但运行信息检查超时。请检查现有后台服务。{error}"),
                )
            } else {
                incompatible(error)
            },
        );
    }
    client.clear_deadline()?;
    Ok(Some(client))
}

fn reap_child(mut child: Child) -> io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("freesync-daemon-reaper".into())
        .spawn(move || {
            let _ = child.wait();
        })
}

fn launch_daemon() -> io::Result<PathBuf> {
    let executable = daemon_executable(&std::env::current_exe()?)?;
    let log_path = endpoint_path().with_file_name("freesyncd.startup.log");
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    options.create(true).write(true);
    if fs::metadata(&log_path).is_ok_and(|meta| meta.len() > 1024 * 1024) {
        options.truncate(true);
    } else {
        options.append(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let log = options.open(&log_path)?;
    let mut command = Command::new(&executable);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(log);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let child = spawn_daemon(&mut command).map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("无法启动后台服务 {}，{error}", executable.display()),
        )
    })?;
    // Every child is reaped, including a losing concurrent starter or a daemon
    // that becomes ready only after the UI's startup deadline has expired.
    drop(reap_child(child)?);
    Ok(log_path)
}

fn spawn_daemon(command: &mut Command) -> io::Result<Child> {
    #[cfg(unix)]
    unix_shutdown_signals::prepare(command)?;
    command.spawn()
}

#[cfg(unix)]
#[allow(unsafe_code)]
mod unix_shutdown_signals {
    use super::*;
    use std::mem::MaybeUninit;
    use std::os::unix::process::CommandExt;

    pub(super) fn prepare(command: &mut Command) -> io::Result<()> {
        let mut signals = MaybeUninit::uninit();
        // SAFETY: sigemptyset initializes the output before sigaddset uses it.
        // Construct the set before fork so the child only performs one syscall.
        let signals = unsafe {
            if libc::sigemptyset(signals.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            let mut signals = signals.assume_init();
            if libc::sigaddset(&mut signals, libc::SIGTERM) != 0
                || libc::sigaddset(&mut signals, libc::SIGINT) != 0
            {
                return Err(io::Error::last_os_error());
            }
            signals
        };
        // GCD background workers can block these signals. The child must not
        // inherit that mask, or Tokio's shutdown handlers never receive them.
        // SAFETY: The closure runs after fork in the single-threaded child.
        // sigprocmask is async-signal-safe. It only unblocks the two shutdown
        // signals, preserves every other signal and never changes the UI mask.
        // No allocation, logging, locks or other non-signal-safe work runs here.
        unsafe {
            command.pre_exec(move || {
                if libc::sigprocmask(libc::SIG_UNBLOCK, &signals, std::ptr::null_mut()) != 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(())
                }
            });
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::super::*;
        use std::mem::MaybeUninit;

        const CHILD_MODE: &str = "FREESYNC_IPC_SIGNAL_MASK_CHILD";
        const CHILD_TEST: &str =
            "service::unix_shutdown_signals::tests::spawned_daemon_signal_mask_child";

        struct RestoreSignalMask(libc::sigset_t);

        impl Drop for RestoreSignalMask {
            fn drop(&mut self) {
                // SAFETY: The saved set is initialized, and this only restores
                // the mask of the dedicated launcher test thread.
                unsafe {
                    libc::pthread_sigmask(libc::SIG_SETMASK, &self.0, std::ptr::null_mut());
                }
            }
        }

        fn current_mask() -> libc::sigset_t {
            let mut mask = MaybeUninit::uninit();
            // SAFETY: A null input only queries this thread's signal mask and
            // pthread_sigmask initializes the output on success.
            let result = unsafe {
                libc::pthread_sigmask(libc::SIG_BLOCK, std::ptr::null(), mask.as_mut_ptr())
            };
            assert_eq!(result, 0);
            // SAFETY: The successful call initialized mask.
            unsafe { mask.assume_init() }
        }

        fn blocked(mask: &libc::sigset_t, signal: libc::c_int) -> bool {
            // SAFETY: mask is an initialized signal set and callers use valid
            // signal numbers supplied by libc.
            let result = unsafe { libc::sigismember(mask, signal) };
            assert_ne!(result, -1);
            result != 0
        }

        fn mask_members(mask: &libc::sigset_t) -> Vec<libc::c_int> {
            // Include every representable bit without reading padding bytes.
            (1..=(std::mem::size_of::<libc::sigset_t>() * 8) as libc::c_int)
                .filter(|signal| {
                    // SAFETY: sigismember rejects invalid signal numbers.
                    unsafe { libc::sigismember(mask, *signal) == 1 }
                })
                .collect()
        }

        #[test]
        fn spawned_daemon_signal_mask_child() {
            if std::env::var_os(CHILD_MODE).is_none() {
                return;
            }
            let mask = current_mask();
            assert!(
                !blocked(&mask, libc::SIGTERM),
                "child inherited blocked SIGTERM"
            );
            assert!(
                !blocked(&mask, libc::SIGINT),
                "child inherited blocked SIGINT"
            );
            assert!(
                blocked(&mask, libc::SIGUSR1),
                "unrelated signal mask was cleared"
            );
        }

        #[test]
        fn daemon_spawn_unblocks_shutdown_signals_without_changing_the_launcher_mask() {
            let _process_guard = PROCESS_SPAWN_AND_LEASE_TEST_LOCK.lock().unwrap();
            std::thread::spawn(|| {
                let original = current_mask();
                let _restore = RestoreSignalMask(original);
                let mut inherited = original;
                // SAFETY: inherited is initialized. Only this dedicated test
                // thread changes its mask, and RestoreSignalMask restores it.
                unsafe {
                    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGUSR1] {
                        assert_eq!(libc::sigaddset(&mut inherited, signal), 0);
                    }
                    assert_eq!(
                        libc::pthread_sigmask(libc::SIG_SETMASK, &inherited, std::ptr::null_mut(),),
                        0
                    );
                }
                let before = mask_members(&current_mask());
                let mut command = Command::new(std::env::current_exe().unwrap());
                command
                    .arg("--exact")
                    .arg(CHILD_TEST)
                    .arg("--nocapture")
                    .env(CHILD_MODE, "1")
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                let output = spawn_daemon(&mut command)
                    .unwrap()
                    .wait_with_output()
                    .unwrap();
                assert_eq!(mask_members(&current_mask()), before);
                assert!(
                    output.status.success(),
                    "signal-mask child failed ({})\n{}\n{}",
                    output.status,
                    String::from_utf8_lossy(&output.stdout),
                    String::from_utf8_lossy(&output.stderr),
                );
                assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            })
            .join()
            .unwrap();
        }
    }
}

fn daemon_executable(ui: &Path) -> io::Result<PathBuf> {
    let name = if cfg!(windows) {
        "freesyncd.exe"
    } else {
        "freesyncd"
    };
    let path = ui.with_file_name(name);
    if path.is_file() {
        return Ok(path);
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "未找到同版本后台程序，请从完整 FreeSync 安装包启动",
    ))
}

/// The lock file remains on disk. Unlinking a held lock would allow a second
/// process to lock a different inode at the same name.
pub struct DaemonLease {
    _file: File,
    published_token: Option<String>,
}

impl DaemonLease {
    pub fn acquire() -> io::Result<Self> {
        let path = endpoint_path().with_file_name("freesyncd.lock");
        let file = acquire_file(&path)?;
        Ok(Self {
            _file: file,
            published_token: None,
        })
    }

    pub fn publish(&mut self, endpoint: &Endpoint) -> io::Result<()> {
        write_endpoint(endpoint)?;
        self.published_token = Some(endpoint.token.clone());
        Ok(())
    }
}

fn acquire_file(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path)?;
    file.try_lock().map_err(|error| {
        io::Error::other(format!(
            "FreeSync 后台服务已在此用户会话运行，或无法取得实例锁，{error}"
        ))
    })?;
    Ok(file)
}

impl Drop for DaemonLease {
    fn drop(&mut self) {
        if let Some(token) = &self.published_token
            && read_endpoint().is_ok_and(|endpoint| endpoint.token == *token)
        {
            remove_endpoint();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use super::super::{FeatureStatus, PROTOCOL_VERSION, Request, Response, RuntimeInfo};
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;

    fn mock_daemon(
        handler: impl FnOnce(TcpStream) + Send + 'static,
    ) -> (Endpoint, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = Endpoint {
            address: listener.local_addr().unwrap(),
            token: "fixture-token".into(),
            protocol_version: PROTOCOL_VERSION,
        };
        let worker = std::thread::spawn(move || {
            handler(listener.accept().unwrap().0);
        });
        (endpoint, worker)
    }

    fn request(stream: &mut TcpStream) -> Request {
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn reply(stream: &mut TcpStream, response: Response) {
        let mut bytes = serde_json::to_vec(&response).unwrap();
        bytes.push(b'\n');
        let _ = stream.write_all(&bytes);
    }

    fn runtime() -> RuntimeInfo {
        RuntimeInfo {
            version: "fixture".into(),
            platform: "test".into(),
            pairing_port: 24800,
            session_port: 24801,
            log_directory: "logs".into(),
            sharing_paused: false,
            input_capture: FeatureStatus {
                ready: true,
                message: "ready".into(),
            },
            paste_capture: FeatureStatus {
                ready: true,
                message: "ready".into(),
            },
        }
    }

    #[test]
    fn legacy_daemon_is_reported_instead_of_being_accepted_as_ready() {
        let (endpoint, worker) = mock_daemon(|mut stream| {
            assert!(matches!(request(&mut stream), Request::Hello { .. }));
            reply(
                &mut stream,
                Response::HelloAck {
                    daemon: "old-freesyncd".into(),
                },
            );
            assert!(matches!(request(&mut stream), Request::GetRuntimeInfo));
            reply(
                &mut stream,
                Response::Error {
                    message: "unknown request GetRuntimeInfo".into(),
                },
            );
        });
        let error = match probe_endpoint(
            &endpoint,
            "fixture",
            Instant::now() + Duration::from_secs(1),
        ) {
            Err(error) => error,
            Ok(_) => panic!("legacy daemon was accepted"),
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("退出旧版后台"));
        worker.join().unwrap();
    }

    #[test]
    fn compatible_probe_returns_a_client_without_the_startup_deadline() {
        let (endpoint, worker) = mock_daemon(|mut stream| {
            assert!(matches!(request(&mut stream), Request::Hello { .. }));
            reply(
                &mut stream,
                Response::HelloAck {
                    daemon: "freesyncd".into(),
                },
            );
            assert!(matches!(request(&mut stream), Request::GetRuntimeInfo));
            reply(&mut stream, Response::RuntimeInfo { info: runtime() });
            assert!(matches!(request(&mut stream), Request::GetStatus));
            reply(
                &mut stream,
                Response::Status {
                    state: "ready".into(),
                    device_name: "Local".into(),
                    device_id: "local".into(),
                },
            );
        });
        let mut client = probe_endpoint(
            &endpoint,
            "fixture",
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap()
        .unwrap();
        assert!(client.deadline.is_none());
        assert_eq!(client.get_status().unwrap(), "ready");
        worker.join().unwrap();
    }

    #[test]
    fn handshake_and_runtime_share_one_absolute_deadline() {
        let (endpoint, worker) = mock_daemon(|mut stream| {
            assert!(matches!(request(&mut stream), Request::Hello { .. }));
            reply(
                &mut stream,
                Response::HelloAck {
                    daemon: "freesyncd".into(),
                },
            );
            assert!(matches!(request(&mut stream), Request::GetRuntimeInfo));
            reply(&mut stream, Response::RuntimeInfo { info: runtime() });
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut client = IpcClient::connect_endpoint(&endpoint, "fixture", Some(deadline)).unwrap();
        // Inspect the same absolute value at each completed protocol stage.
        // No fixed sleep must fit inside a 100 ms CI scheduling window.
        assert_eq!(client.deadline, Some(deadline));
        assert_eq!(client.get_runtime_info().unwrap().version, "fixture");
        assert_eq!(client.deadline, Some(deadline));
        worker.join().unwrap();
    }

    #[test]
    fn expired_startup_budget_cannot_be_cleared_or_restarted_for_runtime() {
        let (endpoint, worker) = mock_daemon(|mut stream| {
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            assert!(matches!(request(&mut stream), Request::Hello { .. }));
            reply(
                &mut stream,
                Response::HelloAck {
                    daemon: "freesyncd".into(),
                },
            );
            let mut byte = [0];
            assert_eq!(stream.read(&mut byte).unwrap(), 0);
        });
        let mut client = IpcClient::connect_endpoint(
            &endpoint,
            "fixture",
            Some(Instant::now() + Duration::from_secs(5)),
        )
        .unwrap();
        // Simulate the budget expiring between phases without scheduler timing.
        let expired = Instant::now() - Duration::from_secs(1);
        client.deadline = Some(expired);
        assert_eq!(
            client.clear_deadline().unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        assert_eq!(client.deadline, Some(expired));
        assert_eq!(
            client.get_runtime_info().unwrap_err().kind(),
            io::ErrorKind::TimedOut
        );
        worker.join().unwrap();
    }

    #[test]
    fn trickling_handshake_bytes_do_not_extend_the_startup_deadline() {
        let (endpoint, worker) = mock_daemon(|mut stream| {
            let _ = request(&mut stream);
            for byte in b"{\"type\":\"HelloAck\",\"payload\":{\"daemon\":\"freesyncd\"}}\n" {
                if stream.write_all(&[*byte]).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
        });
        let started = Instant::now();
        assert!(matches!(
            probe_endpoint(&endpoint, "fixture", started + Duration::from_millis(80)),
            Ok(None)
        ));
        assert!(started.elapsed() < Duration::from_millis(400));
        worker.join().unwrap();
    }

    #[test]
    fn expired_deadline_never_connects_and_children_are_reaped() {
        let _process_guard = PROCESS_SPAWN_AND_LEASE_TEST_LOCK.lock().unwrap();
        assert_eq!(
            super::super::remaining_timeout(Some(Instant::now()), Duration::from_secs(5))
                .unwrap_err()
                .kind(),
            io::ErrorKind::TimedOut
        );
        let child = Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        reap_child(child).unwrap().join().unwrap();
    }

    #[test]
    fn process_lease_excludes_a_second_handle_and_releases_on_drop() {
        let _process_guard = PROCESS_SPAWN_AND_LEASE_TEST_LOCK.lock().unwrap();
        let directory = std::env::temp_dir().join(format!("freesync-lease-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let path = directory.join("lock");
        let first = acquire_file(&path).unwrap();
        assert!(acquire_file(&path).is_err());
        drop(first);
        drop(acquire_file(&path).unwrap());
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn daemon_resolution_requires_a_sibling_binary() {
        let directory =
            std::env::temp_dir().join(format!("freesync-binary-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let ui = directory.join("freesync-ui");
        assert!(daemon_executable(&ui).is_err());
        let daemon = ui.with_file_name(if cfg!(windows) {
            "freesyncd.exe"
        } else {
            "freesyncd"
        });
        fs::write(&daemon, b"fixture").unwrap();
        assert_eq!(daemon_executable(&ui).unwrap(), daemon);
        fs::remove_dir_all(directory).unwrap();
    }
}
