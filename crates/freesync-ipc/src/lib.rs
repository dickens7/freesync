use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub mod service;

pub use freesync_protocol::{
    ClipboardData, ClipboardFilePreview, ClipboardOfferInfo, ClipboardOfferKind, DiscoveredDevice,
    FeatureStatus, FileOfferInfo, LayoutDevice, PROTOCOL_VERSION, PendingPairing, Request,
    Response, RuntimeInfo, ScreenLayout, SessionInfo, TransferDirection, TransferInfo,
    TransferState,
};
use serde::{Deserialize, Serialize};

pub const MAX_IPC_LINE_BYTES: usize = 16 * 1024 * 1024;
static ENDPOINT_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Serialize, Deserialize)]
pub struct Endpoint {
    pub address: SocketAddr,
    pub token: String,
    pub protocol_version: u32,
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Endpoint")
            .field("address", &self.address)
            .field("token", &"<redacted>")
            .field("protocol_version", &self.protocol_version)
            .finish()
    }
}

pub fn endpoint_path() -> PathBuf {
    std::env::var_os("FREESYNC_RUNTIME_DIR")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("freesyncd.endpoint.json")
}

pub fn write_endpoint(endpoint: &Endpoint) -> io::Result<()> {
    let path = endpoint_path();
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| io::Error::other("endpoint path has no parent"))?;
    fs::create_dir_all(parent)?;
    let data = serde_json::to_vec_pretty(endpoint).map_err(io::Error::other)?;
    let pid = std::process::id();
    for _ in 0..32 {
        let counter = ENDPOINT_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temporary_path = parent.join(format!(".freesyncd.endpoint.{pid}.{counter}.tmp"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temporary_path) {
            Ok(mut file) => {
                let write_result = file.write_all(&data).and_then(|()| file.sync_all());
                drop(file);
                if let Err(error) = write_result {
                    let _ = fs::remove_file(&temporary_path);
                    return Err(error);
                }
                if let Err(error) = fs::rename(&temporary_path, &path) {
                    let _ = fs::remove_file(&temporary_path);
                    return Err(error);
                }
                return Ok(());
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "unable to allocate temporary endpoint file",
    ))
}

pub fn read_endpoint() -> io::Result<Endpoint> {
    let path = endpoint_path();
    if fs::symlink_metadata(&path)?.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing to read symlinked IPC endpoint",
        ));
    }
    let file = File::open(&path)?;
    let endpoint: Endpoint = serde_json::from_reader(file).map_err(io::Error::other)?;
    if !endpoint.address.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "refusing non-loopback IPC endpoint",
        ));
    }
    Ok(endpoint)
}

pub fn remove_endpoint() {
    let _ = fs::remove_file(endpoint_path());
}

fn remaining_timeout(deadline: Option<Instant>, maximum: Duration) -> io::Result<Duration> {
    let remaining = deadline.map_or(maximum, |at| {
        at.saturating_duration_since(Instant::now()).min(maximum)
    });
    if remaining.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "IPC startup deadline expired",
        ));
    }
    Ok(remaining)
}

pub struct IpcClient {
    reader: BufReader<TcpStream>,
    writer: BufWriter<TcpStream>,
    broken: bool,
    deadline: Option<Instant>,
}

impl IpcClient {
    pub fn connect(client_name: &str) -> io::Result<Self> {
        Self::connect_endpoint(&read_endpoint()?, client_name, None)
    }

    pub(crate) fn connect_endpoint(
        endpoint: &Endpoint,
        client_name: &str,
        deadline: Option<Instant>,
    ) -> io::Result<Self> {
        if !endpoint.address.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "refusing non-loopback IPC endpoint",
            ));
        }
        if endpoint.protocol_version != PROTOCOL_VERSION {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unsupported IPC protocol version",
            ));
        }
        let timeout = remaining_timeout(deadline, Duration::from_secs(2))?;
        let stream = TcpStream::connect_timeout(&endpoint.address, timeout)?;
        stream.set_read_timeout(Some(remaining_timeout(deadline, Duration::from_secs(5))?))?;
        stream.set_write_timeout(Some(remaining_timeout(deadline, Duration::from_secs(5))?))?;

        let reader = BufReader::new(stream.try_clone()?);
        let writer = BufWriter::new(stream);
        let mut client = Self {
            reader,
            writer,
            broken: false,
            deadline,
        };

        let response = client.request(Request::Hello {
            token: endpoint.token.clone(),
            client: client_name.to_owned(),
        })?;

        match response {
            Response::HelloAck { .. } => Ok(client),
            Response::Error { message } => {
                Err(io::Error::new(io::ErrorKind::PermissionDenied, message))
            }
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC handshake response",
            )),
        }
    }

    pub(crate) fn clear_deadline(&mut self) -> io::Result<()> {
        // A completed response can arrive after an OS timeout's granularity or
        // a scheduling delay. Recheck the total budget before accepting startup.
        remaining_timeout(self.deadline, Duration::from_secs(5))?;
        self.deadline = None;
        self.reader
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(5)))?;
        self.writer
            .get_ref()
            .set_write_timeout(Some(Duration::from_secs(5)))
    }

    fn update_io_timeout(&self) -> io::Result<()> {
        let timeout = remaining_timeout(self.deadline, Duration::from_secs(5))?;
        self.reader.get_ref().set_read_timeout(Some(timeout))?;
        self.writer.get_ref().set_write_timeout(Some(timeout))
    }

    fn send_until_deadline(&mut self, request: &Request) -> io::Result<()> {
        // Startup probes use small requests. Keep the absolute budget across
        // partial socket writes, as well as across the Hello and runtime probes.
        debug_assert!(self.writer.buffer().is_empty());
        let mut bytes = serde_json::to_vec(request).map_err(io::Error::other)?;
        bytes.push(b'\n');
        let mut remaining = bytes.as_slice();
        while !remaining.is_empty() {
            self.update_io_timeout()?;
            let written = self.writer.get_mut().write(remaining)?;
            if written == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "IPC request write stopped",
                ));
            }
            remaining = &remaining[written..];
        }
        Ok(())
    }

    fn read_until_deadline(&mut self) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        loop {
            // A peer trickling bytes must not reset the total startup budget.
            self.update_io_timeout()?;
            let available = self.reader.fill_buf()?;
            if available.is_empty() {
                return Ok(bytes);
            }
            let available = &available[..available.len().min(MAX_IPC_LINE_BYTES + 1 - bytes.len())];
            let newline = available.iter().position(|byte| *byte == b'\n');
            let count = newline.map_or(available.len(), |index| index + 1);
            bytes.extend_from_slice(&available[..count]);
            self.reader.consume(count);
            if newline.is_some() || bytes.len() > MAX_IPC_LINE_BYTES {
                return Ok(bytes);
            }
        }
    }

    pub fn get_status(&mut self) -> io::Result<String> {
        let (state, _, _) = self.get_status_info()?;
        Ok(state)
    }

    pub fn get_runtime_info(&mut self) -> io::Result<RuntimeInfo> {
        match self.request(Request::GetRuntimeInfo)? {
            Response::RuntimeInfo { info } => Ok(info),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC runtime information response",
            )),
        }
    }

    pub fn set_sharing_paused(&mut self, paused: bool) -> io::Result<()> {
        match self.request(Request::SetSharingPaused { paused })? {
            Response::SharingUpdated => Ok(()),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected sharing response",
            )),
        }
    }

    pub fn list_transfers(&mut self) -> io::Result<Vec<TransferInfo>> {
        match self.request(Request::ListTransfers)? {
            Response::Transfers { transfers } => Ok(transfers),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC transfers response",
            )),
        }
    }

    pub fn cancel_transfer(
        &mut self,
        session_id: &str,
        transfer_id: &str,
        direction: TransferDirection,
    ) -> io::Result<()> {
        match self.request(Request::CancelTransfer {
            session_id: session_id.into(),
            transfer_id: transfer_id.into(),
            direction,
        })? {
            Response::TransferCancelled => Ok(()),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC transfer cancellation response",
            )),
        }
    }

    pub fn get_status_info(&mut self) -> io::Result<(String, String, String)> {
        match self.request(Request::GetStatus)? {
            Response::Status {
                state,
                device_name,
                device_id,
            } => Ok((state, device_name, device_id)),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC status response",
            )),
        }
    }

    pub fn list_devices(&mut self) -> io::Result<Vec<DiscoveredDevice>> {
        match self.request(Request::ListDevices)? {
            Response::Devices { devices } => Ok(devices),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC devices response",
            )),
        }
    }

    pub fn list_pending_pairings(&mut self) -> io::Result<Vec<PendingPairing>> {
        match self.request(Request::ListPendingPairings)? {
            Response::PendingPairings { pairings } => Ok(pairings),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC pending pairings response",
            )),
        }
    }

    pub fn list_sessions(&mut self) -> io::Result<Vec<SessionInfo>> {
        match self.request(Request::ListSessions)? {
            Response::Sessions { sessions } => Ok(sessions),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC sessions response",
            )),
        }
    }

    pub fn start_pairing(&mut self, device_id: &str) -> io::Result<()> {
        match self.request(Request::StartPairing {
            device_id: device_id.to_owned(),
        })? {
            Response::PairingStarted => Ok(()),
            Response::PairingResult { paired: true, .. } => Ok(()),
            Response::PairingResult {
                paired: false,
                message,
            } => Err(io::Error::other(message)),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC pairing response",
            )),
        }
    }

    pub fn connect_device(&mut self, device_id: &str) -> io::Result<()> {
        match self.request(Request::ConnectDevice {
            device_id: device_id.to_owned(),
        })? {
            Response::ConnectionStarted => Ok(()),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC connect response",
            )),
        }
    }

    pub fn add_manual_device(
        &mut self,
        address: &str,
        pairing_port: u16,
        session_port: u16,
    ) -> io::Result<DiscoveredDevice> {
        match self.request(Request::AddManualDevice {
            address: address.to_owned(),
            pairing_port,
            session_port,
        })? {
            Response::DeviceAdded { device } => Ok(device),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected manual device response",
            )),
        }
    }

    pub fn decide_pairing(&mut self, session_id: &str, accepted: bool) -> io::Result<()> {
        match self.request(Request::DecidePairing {
            session_id: session_id.to_owned(),
            accepted,
        })? {
            Response::PairingStarted => Ok(()),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC pairing decision response",
            )),
        }
    }

    pub fn revoke_device(&mut self, device_id: &str) -> io::Result<()> {
        match self.request(Request::RevokeDevice {
            device_id: device_id.to_owned(),
        })? {
            Response::DeviceRevoked => Ok(()),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC revoke response",
            )),
        }
    }

    pub fn read_clipboard(&mut self) -> io::Result<Option<ClipboardData>> {
        match self.request(Request::GetClipboard)? {
            Response::Clipboard { content } => Ok(content),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC clipboard response",
            )),
        }
    }

    pub fn write_clipboard(&mut self, content: ClipboardData) -> io::Result<()> {
        match self.request(Request::SetClipboard { content })? {
            Response::ClipboardUpdated => Ok(()),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC clipboard update response",
            )),
        }
    }

    pub fn clear_clipboard(&mut self) -> io::Result<()> {
        match self.request(Request::ClearClipboard)? {
            Response::ClipboardUpdated => Ok(()),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC clipboard clear response",
            )),
        }
    }

    pub fn transfer_directory(&mut self) -> io::Result<String> {
        match self.request(Request::GetTransferDirectory)? {
            Response::TransferDirectory { path } => Ok(path),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC transfer directory response",
            )),
        }
    }

    pub fn list_clipboard_offers(&mut self) -> io::Result<Vec<ClipboardOfferInfo>> {
        match self.request(Request::ListClipboardOffers)? {
            Response::ClipboardOffers { offers } => Ok(offers),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC clipboard offers response",
            )),
        }
    }

    pub fn paste_clipboard_offer(&mut self, session_id: &str, offer_id: &str) -> io::Result<()> {
        match self.request(Request::PasteClipboardOffer {
            session_id: session_id.to_owned(),
            offer_id: offer_id.to_owned(),
        })? {
            Response::ClipboardPasteStarted => Ok(()),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC clipboard paste response",
            )),
        }
    }

    pub fn list_file_offers(&mut self) -> io::Result<Vec<FileOfferInfo>> {
        match self.request(Request::ListFileOffers)? {
            Response::FileOffers { offers } => Ok(offers),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC file offers response",
            )),
        }
    }

    pub fn paste_file_offer(&mut self, session_id: &str, offer_id: &str) -> io::Result<()> {
        match self.request(Request::PasteFileOffer {
            session_id: session_id.to_owned(),
            offer_id: offer_id.to_owned(),
        })? {
            Response::FilePasteStarted => Ok(()),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC file paste response",
            )),
        }
    }

    pub fn send_file(&mut self, session_id: &str, path: &str) -> io::Result<()> {
        match self.request(Request::SendFile {
            session_id: session_id.to_owned(),
            path: path.to_owned(),
        })? {
            Response::FileSendStarted => Ok(()),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC file send response",
            )),
        }
    }

    pub fn get_layout(&mut self) -> io::Result<ScreenLayout> {
        match self.request(Request::GetLayout)? {
            Response::Layout { layout } => Ok(layout),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC layout response",
            )),
        }
    }

    pub fn set_layout(&mut self, layout: ScreenLayout) -> io::Result<()> {
        match self.request(Request::SetLayout { layout })? {
            Response::Layout { .. } => Ok(()),
            Response::Error { message } => Err(io::Error::other(message)),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unexpected IPC layout update response",
            )),
        }
    }

    fn request(&mut self, request: Request) -> io::Result<Response> {
        if self.broken {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "IPC connection was closed after a previous IO error",
            ));
        }
        let result = (|| -> io::Result<Response> {
            let bytes = if self.deadline.is_some() {
                self.send_until_deadline(&request)?;
                self.read_until_deadline()?
            } else {
                serde_json::to_writer(&mut self.writer, &request).map_err(io::Error::other)?;
                self.writer.write_all(b"\n")?;
                self.writer.flush()?;
                let mut bytes = Vec::new();
                (&mut self.reader)
                    .take((MAX_IPC_LINE_BYTES + 1) as u64)
                    .read_until(b'\n', &mut bytes)?;
                bytes
            };
            if bytes.is_empty() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "IPC connection closed",
                ));
            }
            if bytes.len() > MAX_IPC_LINE_BYTES || *bytes.last().unwrap_or(&0) != b'\n' {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "IPC response exceeds size limit",
                ));
            }
            serde_json::from_slice(&bytes).map_err(io::Error::other)
        })();
        if result.is_err() {
            self.broken = true;
            let _ = self.writer.get_ref().shutdown(Shutdown::Both);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_debug_redacts_token() {
        let ep = Endpoint {
            address: "127.0.0.1:24900".parse().unwrap(),
            token: "super-secret-token".to_owned(),
            protocol_version: PROTOCOL_VERSION,
        };
        let rendered = format!("{ep:?}");
        assert!(!rendered.contains("super-secret-token"));
        assert!(rendered.contains("<redacted>"));
    }
}
