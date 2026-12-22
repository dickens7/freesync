use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Mutex;
use std::time::Duration;

use freesync_identity::{device_id_for_public_key, is_valid_public_key};
use mdns_sd::{ResolvedService, ServiceDaemon, ServiceEvent, ServiceInfo, instance_name_unescaped};
use thiserror::Error;

pub const SERVICE_TYPE: &str = "_freesync._tcp.local.";
pub const DISCOVERY_PROTOCOL_VERSION: u32 = 5;

#[derive(Debug, Error)]
pub enum DiscoveryError {
    #[error("mDNS error: {0}")]
    Mdns(#[from] mdns_sd::Error),

    #[error("invalid discovery property: {0}")]
    InvalidProperty(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceAdvertisement {
    pub device_id: String,
    pub device_name: String,
    pub public_key: [u8; 32],
    pub port: u16,
    pub session_port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredDevice {
    pub instance_name: String,
    pub device_id: String,
    pub device_name: String,
    pub public_key: [u8; 32],
    pub addresses: Vec<IpAddr>,
    pub port: u16,
    pub session_port: u16,
}

impl DeviceAdvertisement {
    pub fn validate(&self) -> Result<(), DiscoveryError> {
        if !is_valid_public_key(&self.public_key) {
            return Err(DiscoveryError::InvalidProperty(
                "public_key is invalid".to_owned(),
            ));
        }
        let expected_id = device_id_for_public_key(&self.public_key);
        if self.device_id != expected_id {
            return Err(DiscoveryError::InvalidProperty(
                "device_id does not match public_key".to_owned(),
            ));
        }
        if self.device_name.is_empty() || self.device_name.len() > 63 {
            return Err(DiscoveryError::InvalidProperty(
                "device_name must contain between 1 and 63 bytes".to_owned(),
            ));
        }
        if self.port == 0 {
            return Err(DiscoveryError::InvalidProperty(
                "port must be non-zero".to_owned(),
            ));
        }
        if self.session_port == 0 {
            return Err(DiscoveryError::InvalidProperty(
                "session_port must be non-zero".to_owned(),
            ));
        }
        Ok(())
    }
}

pub struct DiscoveryService {
    daemon: ServiceDaemon,
    registrations: Mutex<HashSet<String>>,
}

impl DiscoveryService {
    pub fn new() -> Result<Self, DiscoveryError> {
        Ok(Self {
            daemon: ServiceDaemon::new()?,
            registrations: Mutex::new(HashSet::new()),
        })
    }

    pub fn advertise(&self, advertisement: &DeviceAdvertisement) -> Result<String, DiscoveryError> {
        advertisement.validate()?;
        let instance_name = format!("FreeSync-{}", advertisement.device_id);
        let host_name = format!("{}.local.", advertisement.device_id);
        let properties = [
            ("version", DISCOVERY_PROTOCOL_VERSION.to_string()),
            ("device_id", advertisement.device_id.clone()),
            ("device_name", advertisement.device_name.clone()),
            ("public_key", hex::encode(advertisement.public_key)),
            ("session_port", advertisement.session_port.to_string()),
        ];
        let service = ServiceInfo::new(
            SERVICE_TYPE,
            &instance_name,
            &host_name,
            "",
            advertisement.port,
            &properties[..],
        )?
        .enable_addr_auto();
        let fullname = service.get_fullname().to_owned();
        self.daemon.register(service)?;
        self.registrations
            .lock()
            .expect("discovery registration mutex poisoned")
            .insert(fullname.clone());
        Ok(fullname)
    }

    pub fn browse(&self) -> Result<mdns_sd::Receiver<ServiceEvent>, DiscoveryError> {
        Ok(self.daemon.browse(SERVICE_TYPE)?)
    }

    pub fn shutdown(&self) -> Result<(), DiscoveryError> {
        let registrations = self
            .registrations
            .lock()
            .expect("discovery registration mutex poisoned")
            .drain()
            .collect::<Vec<_>>();
        for fullname in registrations {
            if let Ok(receiver) = self.daemon.unregister(&fullname) {
                let _ = receiver.recv_timeout(Duration::from_millis(250));
            }
        }
        if let Ok(receiver) = self.daemon.shutdown() {
            let _ = receiver.recv_timeout(Duration::from_millis(250));
        }
        Ok(())
    }
}

impl Drop for DiscoveryService {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

pub fn parse_resolved_service(
    service: &ResolvedService,
) -> Result<Option<DiscoveredDevice>, DiscoveryError> {
    let Some(version) = service.get_property_val_str("version") else {
        return Ok(None);
    };
    if version.parse::<u32>().ok() != Some(DISCOVERY_PROTOCOL_VERSION) {
        return Ok(None);
    }
    let Some(device_id) = service.get_property_val_str("device_id") else {
        return Ok(None);
    };
    let Some(device_name) = service.get_property_val_str("device_name") else {
        return Ok(None);
    };
    let Some(public_key_hex) = service.get_property_val_str("public_key") else {
        return Ok(None);
    };
    let Ok(public_key) = decode_public_key(public_key_hex) else {
        return Ok(None);
    };
    if !is_valid_public_key(&public_key) || device_id_for_public_key(&public_key) != device_id {
        return Ok(None);
    }
    let Some(session_port) = service
        .get_property_val_str("session_port")
        .and_then(|value| value.parse::<u16>().ok())
        .filter(|port| *port != 0)
    else {
        return Ok(None);
    };
    let advertisement = DeviceAdvertisement {
        device_id: device_id.to_owned(),
        device_name: device_name.to_owned(),
        public_key,
        port: service.get_port(),
        session_port,
    };
    if advertisement.validate().is_err() {
        return Ok(None);
    }
    let addresses = service
        .get_addresses_v4()
        .into_iter()
        .filter(|addr| is_usable_peer_ipv4(*addr))
        .map(IpAddr::V4)
        .collect::<Vec<_>>();
    if addresses.is_empty() {
        return Ok(None);
    }
    Ok(Some(DiscoveredDevice {
        instance_name: instance_name_unescaped(service.get_fullname()),
        device_id: device_id.to_owned(),
        device_name: device_name.to_owned(),
        public_key,
        addresses,
        port: service.get_port(),
        session_port,
    }))
}

pub fn socket_addresses(device: &DiscoveredDevice) -> Vec<SocketAddr> {
    device
        .addresses
        .iter()
        .map(|address| SocketAddr::new(*address, device.port))
        .collect()
}

pub fn session_socket_addresses(device: &DiscoveredDevice) -> Vec<SocketAddr> {
    device
        .addresses
        .iter()
        .map(|address| SocketAddr::new(*address, device.session_port))
        .collect()
}

fn is_usable_peer_ipv4(addr: Ipv4Addr) -> bool {
    !addr.is_loopback()
        && !addr.is_unspecified()
        && !addr.is_broadcast()
        && !addr.is_multicast()
        && !addr.is_documentation()
}

fn decode_public_key(value: &str) -> Result<[u8; 32], DiscoveryError> {
    let bytes = hex::decode(value)
        .map_err(|_| DiscoveryError::InvalidProperty("public_key is not hex".to_owned()))?;
    bytes
        .try_into()
        .map_err(|_| DiscoveryError::InvalidProperty("public_key must contain 32 bytes".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use freesync_identity::DeviceIdentity;

    #[test]
    fn advertisement_rejects_mismatched_identity() {
        let identity = DeviceIdentity::from_secret_bytes([1; 32]);
        let advertisement = DeviceAdvertisement {
            device_id: "wrong".to_owned(),
            device_name: "Device".to_owned(),
            public_key: identity.public_key(),
            port: 1234,
            session_port: 5678,
        };
        assert!(advertisement.validate().is_err());
    }

    #[test]
    fn valid_advertisement_is_accepted() {
        let identity = DeviceIdentity::from_secret_bytes([2; 32]);
        let advertisement = DeviceAdvertisement {
            device_id: identity.device_id(),
            device_name: "Device".to_owned(),
            public_key: identity.public_key(),
            port: 1234,
            session_port: 5678,
        };
        assert!(advertisement.validate().is_ok());
    }

    #[test]
    fn advertisement_rejects_invalid_name_and_port() {
        let identity = DeviceIdentity::from_secret_bytes([3; 32]);
        let mut advertisement = DeviceAdvertisement {
            device_id: identity.device_id(),
            device_name: String::new(),
            public_key: identity.public_key(),
            port: 1234,
            session_port: 5678,
        };
        assert!(advertisement.validate().is_err());
        advertisement.device_name = "Device".to_owned();
        advertisement.port = 0;
        assert!(advertisement.validate().is_err());
    }

    #[test]
    fn discovery_filters_non_routable_peer_ipv4_addresses() {
        assert!(!is_usable_peer_ipv4(Ipv4Addr::LOCALHOST));
        assert!(!is_usable_peer_ipv4(Ipv4Addr::UNSPECIFIED));
        assert!(!is_usable_peer_ipv4(Ipv4Addr::BROADCAST));
        assert!(!is_usable_peer_ipv4(Ipv4Addr::new(224, 0, 0, 251)));
        assert!(is_usable_peer_ipv4(Ipv4Addr::new(192, 168, 1, 42)));
        assert!(is_usable_peer_ipv4(Ipv4Addr::new(10, 0, 0, 5)));
    }
}
