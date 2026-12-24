# FreeSync

FreeSync is a native Windows and macOS desktop application for sharing a keyboard,
mouse, clipboard, and files between trusted devices.

## Everyday use

1. Extract the complete package on both devices. Open FreeSync.app on macOS or
   Start-FreeSync.cmd on Windows. The interface starts its bundled background
   service and verifies authenticated local IPC before reporting it online.
2. On macOS, allow Accessibility and Input Monitoring for the running build.
   Check the actual listener status under 设置与诊断.
3. Open 设备, select the intended computer, and compare the pairing code on both
   devices before approving. If discovery is unavailable, add its IP address and
   the ports shown on the other device.
4. Open 屏幕布局 and place the other device to the left, right, above, or below.
   Valid changes are saved immediately and survive service restarts.
5. Copy text, an image, or files on the source device. The other device shows a
   preview. Paste in the target application to request the content on demand.
6. Use 暂停共享 to disconnect data sessions and stop reconnecting. Resume from
   the same button. Trust and layout are preserved, and the paused state survives
   restarts.

The interface separates device discovery, trust, and active connection status.
Trusted devices reconnect automatically, including remembered manual IP entries.
Revoking trust disconnects the peer and prevents automatic reconnection.

## Input and clipboard

Screen control currently uses each device's primary display. Four directions
and differing primary-display resolutions are supported by logical-to-native
coordinate mapping. Layout dimensions are logical units. A device with several
monitors still shares its primary display through this layout.

Control + Option + Escape on macOS, or Ctrl + Alt + Escape on Windows, returns
keyboard and mouse control locally. Foreground application and desktop changes
also release forwarded input. RDP is handled separately from console control.

Text, images, and files use one copy, preview, and paste flow. Payloads are
requested through the authenticated session. File and image transport uses
bounded chunks and disk staging. Native image clipboard APIs can still allocate
an image-sized buffer. The advanced single-file sender requires an explicitly
selected receiving device.

The clipboard page displays active transfer progress and failures. Cancelling an
active transfer removes staged content. Receiving a complete payload prepares
the native clipboard, while a later local copy or target-window change can
prevent automatic paste replay. In that case, return to the intended application
and paste again. Outgoing “已发送” means that the local socket writer finished.
It does not establish that a remote application consumed the content.

The receiving filesystem must support same-directory hard links. Unsupported
filesystems return a visible publication error and preserve existing files.

## Security and service lifecycle

LAN discovery advertises candidate devices. Trust is granted only after mutual
pairing approval and is bound to persistent Ed25519 identities. Sessions use
TLS 1.3 and pinned peer identity, with bounded, sequenced logical channels for
control, input, clipboard, files, and heartbeats.

Local control uses authenticated loopback IPC with a per-process token. A
per-user runtime lock prevents duplicate daemons. Normal shutdown removes the
owned endpoint. Startup failures are shown in the interface and recorded in
freesyncd.startup.log beside the runtime endpoint. Keep the UI and daemon from
the same package together.

Closing the last window or quitting FreeSync exits the interface. The background
service continues sharing until you pause sharing or stop the service. To stop
sharing before closing the interface, choose 暂停共享 and wait for confirmation.
Opening the interface again reconnects to the existing background service.

## Build and verify

The workspace uses Rust 1.100.1.

```bash
cargo fmt --all -- --check
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --locked --release --workspace
```

For development, build both executables before starting the UI. It locates
freesyncd alongside its own executable.

- scripts/package-macos.sh creates the application bundle and archives.
- scripts/package-windows.ps1 creates the Windows package.
- scripts/acceptance-windows-macos.sh and its PowerShell equivalent record local
  automated checks.
- scripts/check-daemon-lifecycle.py checks isolated daemon startup and graceful
  SIGTERM shutdown on macOS. scripts/check-daemon-lifecycle-windows.ps1 checks
  isolated Windows startup and recovery after a forced process termination.
  The Windows check keeps sharing paused and leaves graceful shutdown for
  separate acceptance. Both scripts use fresh private evidence directories.
- [Development and acceptance gates](docs/development-plan.md) distinguishes
  implementation from current device verification.
- [macOS permissions and input](docs/macos-input.md) describes native behavior.
- [Current quality and acceptance record](docs/quality-acceptance-20261224.md)
  records the checks completed for this working tree and the remaining gates.
- [Dual-device acceptance from 2026-12-20](docs/dual-device-acceptance-20261220.md)
  records historical results. Changes made after that report need fresh checks.

Linux adapters are development mocks. Daily-use acceptance targets Windows and
macOS. Real device checks for four-way control, scroll behavior, cancellation,
RDP, sleep recovery, and sustained operation are tracked separately from unit
tests and builds.

## Workspace

- apps/freesync-ui contains the GPUI desktop interface.
- apps/freesyncd contains discovery, session, clipboard, and input orchestration.
- crates contains protocol, configuration, identity, pairing, TLS session,
  platform, IPC, diagnostics, and core libraries.

## License

This project uses the [MIT + NO CLAUDE License (MITNC-1.0)](LICENSE).
