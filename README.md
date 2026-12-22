# FreeSync

FreeSync is a cross-platform desktop tool for sharing keyboard, mouse,
clipboard, and files between trusted devices.

## Stage 0 workspace

The project uses Rust 1.100.1 and a Cargo Workspace.

```text
apps/
  freesync-ui/       GPUI Kit desktop interface
  freesyncd/         background daemon

crates/
  freesync-config/       local configuration
  freesync-core/         business orchestration
  freesync-diagnostics/  file logging
  freesync-discovery/    mDNS device discovery
  freesync-identity/     device identity and trust store
  freesync-ipc/          local daemon IPC transport
  freesync-pairing/      authenticated pairing handshake
  freesync-platform/     platform traits, macOS, Windows and mock adapters
  freesync-protocol/     versioned request and response messages
```

## Stage 1 security boundary

LAN discovery only publishes a candidate device. It does not grant trust.
Each device has a persistent Ed25519 identity. Pairing binds both public keys,
both nonces, and both device IDs into a signed transcript and a six-digit
comparison code. Both sides must approve the candidate before it is written to
the trusted-device store. The daemon now connects this approval step to the GPUI
UI, while unknown devices remain rejected by default and pending requests expire
after one minute.

The daemon publishes only its public identity and pairing port through mDNS.
The UI receives discovery candidates through authenticated loopback IPC. A
candidate is usable for pairing only when its advertised device ID matches its
public key, and the pairing handshake checks the expected ID and key again
before any trust record is written. The UI can list, approve, reject, refresh,
and revoke trust for devices.

## Development commands

```bash
cargo fmt --all -- --check
cargo check --workspace
cargo test --workspace
cargo run -p freesyncd
cargo run -p freesync-ui
```

The daemon keeps its control IPC on the local loopback interface and exposes
only the pairing listener on the LAN. Its IPC endpoint is authenticated with a
per-process token, and the endpoint is removed when the daemon exits.


## Stage 2 authenticated data sessions

Stage 2 adds `freesync-session`. It uses TLS 1.3 with a certificate derived
from the persistent Ed25519 device identity. The client pins the trusted peer
public key and the application handshake signs both device identities, a fresh
session ID, and both nonces.

One TLS connection carries the control, input, clipboard, file, and heartbeat
logical channels. Frames have a protocol version, channel, message type,
monotonic sequence, and bounded payload. The daemon rejects untrusted peers,
invalid signatures, unsupported versions, oversized frames, and non-increasing
sequences. Active sessions check the trust store while receiving frames.

## Windows and macOS acceptance preparation

Use `scripts/acceptance-windows-macos.sh` on macOS or
`scripts/acceptance-windows-macos.ps1` on Windows to run the local build and
test gates. The full pairing, session, permission, and evidence checklist is in
`docs/windows-macos-acceptance.md`.

Run `Start-FreeSync.command` from the extracted macOS package or
`Start-FreeSync.cmd` from the Windows package. Both start a user-session daemon
and the desktop UI. Grant the macOS input permissions to the running build.
Pair the intended devices, then choose the peer's side under 屏幕布局. The
daemon accepts a horizontal handoff only to an unambiguous connected peer.
Move back across the same edge to release control.

Both platforms publish clipboard previews first. A local Cmd+V or Ctrl+V
requests the payload. A shortcut issued across a screen boundary is tied to
the input session. The receiving daemon writes the native clipboard and
replays the paste. File and image transfers use bounded chunks and temporary
files, with no 64 MiB whole-file receive buffer. A native clipboard API may
still allocate an image buffer. See
[Mac and AMD acceptance](docs/dual-device-acceptance-20261220.md).

The unified clipboard contract and remaining acceptance gates are tracked in
[`docs/development-plan.md`](docs/development-plan.md). The file-page path
sender is a transition tool. The final clipboard experience must use the same
copy, preview, paste-triggered transfer, and native-application delivery flow
for text, images, and files.

## Manual IP connection

When mDNS discovery is unavailable, the UI can add a peer by IP. Both devices
must run the same build. The daemon uses TCP port `24800` for pairing and
`24801` for authenticated sessions. Add the peer IP in the UI, verify its
device name and identity, then start pairing and approve the same comparison
code on the other device. Discovery remains available as a fallback.

## License

This project is licensed under the [MIT + NO CLAUDE License (MITNC-1.0)](LICENSE) (`LicenseRef-MITNC-1.0`).
