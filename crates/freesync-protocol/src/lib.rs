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
    GetRuntimeInfo,
    SetSharingPaused {
        paused: bool,
    },
    ListTransfers,
    CancelTransfer {
        session_id: String,
        transfer_id: String,
        direction: TransferDirection,
    },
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
    SharingUpdated,
    Status {
        state: String,
        device_name: String,
        device_id: String,
    },
    RuntimeInfo {
        info: RuntimeInfo,
    },
    Transfers {
        transfers: Vec<TransferInfo>,
    },
    TransferCancelled,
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

impl ScreenLayout {
    pub fn validate(&self) -> Result<(), String> {
        if self.devices.len() > 32 {
            return Err("屏幕布局最多包含 32 台设备".to_owned());
        }
        let mut seen = std::collections::HashSet::new();
        for device in &self.devices {
            if device.device_id.trim().is_empty()
                || device.device_id.len() > 128
                || device.device_id.chars().any(char::is_control)
            {
                return Err("屏幕布局包含无效的设备标识".to_owned());
            }
            if !seen.insert(&device.device_id) {
                return Err("屏幕布局包含重复设备".to_owned());
            }
            if !(16..=65_536).contains(&device.width)
                || !(16..=65_536).contains(&device.height)
                || device.x.checked_add(device.width as i32).is_none()
                || device.y.checked_add(device.height as i32).is_none()
            {
                return Err("屏幕尺寸或坐标超出支持范围".to_owned());
            }
        }
        for (index, left) in self.devices.iter().enumerate().filter(|(_, d)| d.enabled) {
            for right in self.devices[index + 1..].iter().filter(|d| d.enabled) {
                if i64::from(left.x) < i64::from(right.x) + i64::from(right.width)
                    && i64::from(right.x) < i64::from(left.x) + i64::from(left.width)
                    && i64::from(left.y) < i64::from(right.y) + i64::from(right.height)
                    && i64::from(right.y) < i64::from(left.y) + i64::from(left.height)
                {
                    return Err("已启用的屏幕不能重叠，请调整位置或停用其中一台设备".to_owned());
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FeatureStatus {
    pub ready: bool,
    pub message: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RuntimeInfo {
    pub version: String,
    pub platform: String,
    pub pairing_port: u16,
    pub session_port: u16,
    pub log_directory: String,
    #[serde(default)]
    pub sharing_paused: bool,
    pub input_capture: FeatureStatus,
    pub paste_capture: FeatureStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TransferInfo {
    pub transfer_id: String,
    pub session_id: String,
    pub device_name: String,
    pub name: String,
    pub direction: TransferDirection,
    pub total_bytes: u64,
    pub completed_bytes: u64,
    pub state: TransferState,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum TransferDirection {
    Incoming,
    Outgoing,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum TransferState {
    Queued,
    Transferring,
    Preparing,
    Ready,
    Completed,
    Cancelled,
    Failed,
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
        /// Optional sender-side layout units. Older version 5 peers ignore this
        /// field, and messages without it retain their native-coordinate meaning.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        coordinate_space: Option<InputCoordinateSpace>,
    },
    MouseButton {
        button: MouseButtonMessage,
        pressed: bool,
    },
    Scroll {
        delta_x: i32,
        delta_y: i32,
        unit: ScrollUnit,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum ScrollUnit {
    /// 120 units per wheel step. Positive X scrolls right and positive Y up.
    Wheel,
    /// Native logical pixels for a continuous trackpad or precision device.
    Pixels,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct InputCoordinateSpace {
    pub width: u32,
    pub height: u32,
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

    fn layout_device(id: &str, x: i32, y: i32) -> LayoutDevice {
        LayoutDevice {
            device_id: id.to_owned(),
            x,
            y,
            width: 1920,
            height: 1080,
            enabled: true,
        }
    }

    #[test]
    fn layout_validation_accepts_four_adjacent_screens_and_disabled_overlap() {
        let mut layout = ScreenLayout {
            devices: vec![
                layout_device("local", 0, 0),
                layout_device("left", -1920, 0),
                layout_device("right", 1920, 0),
                layout_device("up", 0, -1080),
                layout_device("down", 0, 1080),
            ],
        };
        assert!(layout.validate().is_ok());
        layout.devices.push(LayoutDevice {
            enabled: false,
            ..layout_device("disabled", 0, 0)
        });
        assert!(layout.validate().is_ok());
        layout.devices.last_mut().unwrap().enabled = true;
        assert!(layout.validate().is_err());
    }

    #[test]
    fn layout_validation_rejects_duplicate_ids_invalid_extents_and_overflow() {
        let local = layout_device("local", 0, 0);
        for bad in [
            LayoutDevice {
                enabled: false,
                ..local.clone()
            },
            LayoutDevice {
                width: 0,
                ..layout_device("peer", 1920, 0)
            },
            LayoutDevice {
                height: 65_537,
                ..layout_device("peer", 1920, 0)
            },
            LayoutDevice {
                x: i32::MAX,
                ..layout_device("peer", 1920, 0)
            },
            LayoutDevice {
                y: i32::MAX,
                ..layout_device("peer", 1920, 0)
            },
            layout_device(" ", 1920, 0),
        ] {
            assert!(
                ScreenLayout {
                    devices: vec![local.clone(), bad]
                }
                .validate()
                .is_err()
            );
        }
        assert!(ScreenLayout::default().validate().is_ok());
        assert!(
            ScreenLayout {
                devices: (0..33)
                    .map(|i| LayoutDevice {
                        enabled: false,
                        ..layout_device(&i.to_string(), 0, 0)
                    })
                    .collect()
            }
            .validate()
            .is_err()
        );
    }

    #[test]
    fn runtime_and_transfer_information_round_trips_over_ipc() {
        let runtime = RuntimeInfo {
            version: "0.1.0".into(),
            platform: "macos".into(),
            pairing_port: 24800,
            session_port: 24801,
            log_directory: "/logs".into(),
            sharing_paused: false,
            input_capture: FeatureStatus {
                ready: false,
                message: "waiting".into(),
            },
            paste_capture: FeatureStatus {
                ready: true,
                message: "ready".into(),
            },
        };
        let encoded = serde_json::to_vec(&Response::RuntimeInfo {
            info: runtime.clone(),
        })
        .unwrap();
        assert!(
            matches!(serde_json::from_slice::<Response>(&encoded).unwrap(), Response::RuntimeInfo { info } if info == runtime)
        );
        let transfer = TransferInfo {
            transfer_id: "transfer".into(),
            session_id: "session".into(),
            device_name: "peer".into(),
            name: "large.bin".into(),
            direction: TransferDirection::Incoming,
            total_bytes: u64::from(u32::MAX) + 100,
            completed_bytes: 65_536,
            state: TransferState::Transferring,
            error: None,
        };
        let encoded = serde_json::to_vec(&Response::Transfers {
            transfers: vec![transfer.clone()],
        })
        .unwrap();
        assert!(
            matches!(serde_json::from_slice::<Response>(&encoded).unwrap(), Response::Transfers { transfers } if transfers == vec![transfer])
        );
    }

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
    fn scroll_preserves_direction_precision_and_units_over_json() {
        for unit in [ScrollUnit::Wheel, ScrollUnit::Pixels] {
            let message = BusinessMessage::Input(InputMessage::Scroll {
                delta_x: -30,
                delta_y: 120,
                unit,
            });
            let encoded = serde_json::to_vec(&message).unwrap();
            assert_eq!(
                serde_json::from_slice::<BusinessMessage>(&encoded).unwrap(),
                message
            );
        }
    }

    #[test]
    fn mouse_coordinate_space_preserves_version_five_compatibility() {
        #[derive(Debug, Serialize, Deserialize, PartialEq)]
        enum LegacyInput {
            MouseMove { x: i32, y: i32 },
        }
        let legacy = LegacyInput::MouseMove { x: 100, y: 200 };
        let decoded =
            serde_json::from_str::<InputMessage>(&serde_json::to_string(&legacy).unwrap()).unwrap();
        assert_eq!(
            decoded,
            InputMessage::MouseMove {
                x: 100,
                y: 200,
                coordinate_space: None,
            }
        );
        assert_eq!(
            serde_json::to_string(&decoded).unwrap(),
            serde_json::to_string(&legacy).unwrap(),
        );
        let current = InputMessage::MouseMove {
            x: 100,
            y: 200,
            coordinate_space: Some(InputCoordinateSpace {
                width: 1920,
                height: 1080,
            }),
        };
        let encoded = serde_json::to_string(&current).unwrap();
        assert_eq!(
            serde_json::from_str::<LegacyInput>(&encoded).unwrap(),
            legacy
        );
        assert_eq!(
            serde_json::from_str::<InputMessage>(&encoded).unwrap(),
            current
        );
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

    #[test]
    fn transfer_cancellation_preserves_session_and_direction() {
        let request = Request::CancelTransfer {
            session_id: "session".into(),
            transfer_id: "transfer".into(),
            direction: TransferDirection::Incoming,
        };
        let encoded = serde_json::to_vec(&request).unwrap();
        assert!(
            matches!(serde_json::from_slice::<Request>(&encoded).unwrap(),
                Request::CancelTransfer { session_id, transfer_id, direction: TransferDirection::Incoming }
                    if session_id == "session" && transfer_id == "transfer"
            )
        );
        let encoded = serde_json::to_vec(&Response::TransferCancelled).unwrap();
        assert!(matches!(
            serde_json::from_slice::<Response>(&encoded).unwrap(),
            Response::TransferCancelled
        ));
    }
}
