use serde::{Deserialize, Serialize};

// Version 5 keeps lazy image content as a file-channel transfer and lets the
// local IPC surface image references without materializing the image bytes.
// Keep this in lockstep with the session and discovery versions so older
// binaries fail closed instead of attempting to interpret new messages.
pub const PROTOCOL_VERSION: u32 = 5;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum Request {
    Hello {
        token: String,
        client: String,
    },
    GetStatus,
    ListDevices,
    ListPendingPairings,
    ListSessions,
    StartPairing {
        device_id: String,
    },
    ConnectDevice {
        device_id: String,
    },
    AddManualDevice {
        address: String,
        pairing_port: u16,
        session_port: u16,
    },
    DecidePairing {
        session_id: String,
        accepted: bool,
    },
    RevokeDevice {
        device_id: String,
    },
    GetClipboard,
    SetClipboard {
        content: ClipboardData,
    },
    ClearClipboard,
    GetTransferDirectory,
    ListClipboardOffers,
    PasteClipboardOffer {
        session_id: String,
        offer_id: String,
    },
    ListFileOffers,
    PasteFileOffer {
        session_id: String,
        offer_id: String,
    },
    SendFile {
        session_id: String,
        path: String,
    },
    GetLayout,
    SetLayout {
        layout: ScreenLayout,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum Response {
    HelloAck {
        daemon: String,
    },
    Status {
        state: String,
        device_name: String,
        device_id: String,
    },
    Devices {
        devices: Vec<DiscoveredDevice>,
    },
    PendingPairings {
        pairings: Vec<PendingPairing>,
    },
    Sessions {
        sessions: Vec<SessionInfo>,
    },
    PairingStarted,
    ConnectionStarted,
    DeviceAdded {
        device: DiscoveredDevice,
    },
    PairingResult {
        paired: bool,
        message: String,
    },
    DeviceRevoked,
    Clipboard {
        content: Option<ClipboardData>,
    },
    ClipboardUpdated,
    TransferDirectory {
        path: String,
    },
    ClipboardOffers {
        offers: Vec<ClipboardOfferInfo>,
    },
    ClipboardPasteStarted,
    FileSendStarted,
    FileOffers {
        offers: Vec<FileOfferInfo>,
    },
    FilePasteStarted,
    Layout {
        layout: ScreenLayout,
    },
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "payload")]
pub enum ClipboardData {
    Text(String),
    Image { mime_type: String, data: Vec<u8> },
    ImageReference { mime_type: String, size: u64 },
    Files { files: Vec<ClipboardFilePreview> },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClipboardFilePreview {
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ClipboardOfferKind {
    Text { preview: String, length: u64 },
    Image { mime_type: String, size: u64 },
    Files { files: Vec<ClipboardFilePreview> },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClipboardOfferInfo {
    pub offer_id: String,
    pub session_id: String,
    pub device_name: String,
    pub kind: ClipboardOfferKind,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileOfferInfo {
    pub offer_id: String,
    pub session_id: String,
    pub device_name: String,
    pub files: Vec<ClipboardFilePreview>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ScreenLayout {
    pub devices: Vec<LayoutDevice>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LayoutDevice {
    pub device_id: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiscoveredDevice {
    pub instance_name: String,
    pub device_id: String,
    pub device_name: String,
    pub public_key: [u8; 32],
    pub addresses: Vec<String>,
    pub port: u16,
    pub session_port: u16,
    pub trusted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingPairing {
    pub session_id: String,
    pub device_id: String,
    pub device_name: String,
    pub public_key: [u8; 32],
    pub comparison_code: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionInfo {
    pub session_id: String,
    pub device_id: String,
    pub device_name: String,
    pub state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", content = "payload")]
pub enum BusinessMessage {
    Control(ControlMessage),
    Input(InputMessage),
    Clipboard(ClipboardMessage),
    File(FileMessage),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ControlMessage {
    Ping,
    Pong,
    Close { reason: String },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum InputMessage {
    Key {
        key: String,
        pressed: bool,
    },
    MouseMove {
        x: i32,
        y: i32,
    },
    MouseButton {
        button: MouseButtonMessage,
        pressed: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum MouseButtonMessage {
    Left,
    Right,
    Middle,
    Other(u8),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum ClipboardMessage {
    Text {
        content_id: String,
        text: String,
        #[serde(default)]
        paste_after: bool,
    },
    Image {
        content_id: String,
        mime_type: String,
        data: Vec<u8>,
        #[serde(default)]
        paste_after: bool,
    },
    TextOffer {
        content_id: String,
        preview: String,
        length: u64,
    },
    ImageOffer {
        content_id: String,
        mime_type: String,
        size: u64,
    },
    ContentRequest {
        content_id: String,
        #[serde(default)]
        paste_after: bool,
    },
    FileOffer {
        offer_id: String,
        files: Vec<ClipboardFilePreview>,
    },
    FileRequest {
        offer_id: String,
        #[serde(default)]
        paste_after: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum FileMessage {
    Begin {
        transfer_id: String,
        file_name: String,
        total_size: u64,
        #[serde(default)]
        offer_id: Option<String>,
        #[serde(default)]
        file_index: u32,
        #[serde(default = "default_file_count")]
        file_count: u32,
        #[serde(default)]
        paste_after: bool,
    },
    ImageBegin {
        transfer_id: String,
        content_id: String,
        mime_type: String,
        total_size: u64,
        #[serde(default)]
        paste_after: bool,
    },
    Chunk {
        transfer_id: String,
        offset: u64,
        data: Vec<u8>,
    },
    End {
        transfer_id: String,
    },
    Cancel {
        transfer_id: String,
        reason: String,
    },
}

fn default_file_count() -> u32 {
    1
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum PairingRequest {
    Probe {
        protocol_version: u32,
    },
    Hello {
        protocol_version: u32,
        device_id: String,
        device_name: String,
        public_key: [u8; 32],
        nonce: [u8; 32],
    },
    Confirm {
        session_id: String,
        code: String,
        accepted: bool,
        signature: Vec<u8>,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", content = "payload")]
pub enum PairingResponse {
    Identity {
        protocol_version: u32,
        device_id: String,
        device_name: String,
        public_key: [u8; 32],
        session_port: u16,
    },
    Challenge {
        session_id: String,
        protocol_version: u32,
        device_id: String,
        device_name: String,
        public_key: [u8; 32],
        nonce: [u8; 32],
        signature: Vec<u8>,
        comparison_code: String,
    },
    Result {
        accepted: bool,
        reason: String,
        signature: Vec<u8>,
    },
    Error {
        reason: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn business_messages_round_trip_as_json() {
        let message = BusinessMessage::File(FileMessage::Chunk {
            transfer_id: "transfer-1".to_owned(),
            offset: 12,
            data: vec![1, 2, 3],
        });

        let encoded = serde_json::to_vec(&message).unwrap();
        let decoded: BusinessMessage = serde_json::from_slice(&encoded).unwrap();

        assert_eq!(decoded, message);
    }

    #[test]
    fn business_messages_keep_channel_payloads_distinct() {
        let message = BusinessMessage::Input(InputMessage::MouseButton {
            button: MouseButtonMessage::Other(8),
            pressed: true,
        });

        let encoded = serde_json::to_string(&message).unwrap();
        assert!(encoded.contains("MouseButton"));
        assert!(encoded.contains("Other"));
    }

    #[test]
    fn lazy_file_clipboard_messages_round_trip_as_json() {
        let offer = BusinessMessage::Clipboard(ClipboardMessage::FileOffer {
            offer_id: "offer-1".to_owned(),
            files: vec![ClipboardFilePreview {
                name: "large.iso".to_owned(),
                size: 9 * 1024 * 1024 * 1024,
            }],
        });
        let request = BusinessMessage::Clipboard(ClipboardMessage::FileRequest {
            offer_id: "offer-1".to_owned(),
            paste_after: true,
        });

        for message in [offer, request] {
            let encoded = serde_json::to_vec(&message).unwrap();
            let decoded: BusinessMessage = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(decoded, message);
        }
    }

    #[test]
    fn unified_clipboard_offer_messages_round_trip_as_json() {
        let messages = [
            BusinessMessage::Clipboard(ClipboardMessage::TextOffer {
                content_id: "text-1".to_owned(),
                preview: "hello".to_owned(),
                length: 5,
            }),
            BusinessMessage::Clipboard(ClipboardMessage::ImageOffer {
                content_id: "image-1".to_owned(),
                mime_type: "image/png".to_owned(),
                size: 4096,
            }),
            BusinessMessage::Clipboard(ClipboardMessage::ContentRequest {
                content_id: "text-1".to_owned(),
                paste_after: true,
            }),
            BusinessMessage::Clipboard(ClipboardMessage::Text {
                content_id: "text-1".to_owned(),
                text: "hello".to_owned(),
                paste_after: true,
            }),
        ];

        for message in messages {
            let encoded = serde_json::to_vec(&message).unwrap();
            let decoded: BusinessMessage = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(decoded, message);
        }
    }

    #[test]
    fn file_begin_keeps_lazy_transfer_metadata() {
        let message = BusinessMessage::File(FileMessage::Begin {
            transfer_id: "transfer-1".to_owned(),
            file_name: "large.iso".to_owned(),
            total_size: 9 * 1024 * 1024 * 1024,
            offer_id: Some("offer-1".to_owned()),
            file_index: 1,
            file_count: 3,
            paste_after: true,
        });
        let encoded = serde_json::to_vec(&message).unwrap();
        let decoded: BusinessMessage = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded, message);
    }

    #[test]
    fn image_begin_uses_file_channel_metadata() {
        let message = BusinessMessage::File(FileMessage::ImageBegin {
            transfer_id: "image-transfer-1".to_owned(),
            content_id: "image-offer-1".to_owned(),
            mime_type: "image/png".to_owned(),
            total_size: 128 * 1024 * 1024,
            paste_after: true,
        });
        let encoded = serde_json::to_vec(&message).unwrap();
        let decoded: BusinessMessage = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded, message);
    }

    #[test]
    fn image_reference_round_trips_without_payload_bytes() {
        let message = ClipboardData::ImageReference {
            mime_type: "image/png".to_owned(),
            size: 512 * 1024 * 1024,
        };
        let encoded = serde_json::to_vec(&message).unwrap();
        let decoded: ClipboardData = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(decoded, message);
    }
}
