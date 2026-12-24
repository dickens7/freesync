//! Remember addresses separately from trust. A remembered candidate still has
//! to pass the normal pinned-identity session handshake on every reconnect.
use super::*;
use freesync_config::{config_path, write_private_atomic};

static STORE_LOCK: Mutex<()> = Mutex::new(());

fn store_path() -> io::Result<PathBuf> {
    Ok(config_path()?.with_file_name("known-peers.json"))
}

fn from_record(record: IpcDevice) -> Result<DiscoveredDevice, String> {
    DeviceAdvertisement {
        device_id: record.device_id.clone(),
        device_name: record.device_name.clone(),
        public_key: record.public_key,
        port: record.port,
        session_port: record.session_port,
    }
    .validate()
    .map_err(|error| error.to_string())?;
    let addresses = record
        .addresses
        .iter()
        .map(|address| {
            address
                .parse::<IpAddr>()
                .map_err(|_| "保存的设备地址无效".to_owned())
        })
        .collect::<Result<Vec<_>, _>>()?;
    if addresses.is_empty() {
        return Err("保存的设备缺少地址".into());
    }
    Ok(DiscoveredDevice {
        instance_name: format!("remembered-{}", record.device_id),
        device_id: record.device_id,
        device_name: record.device_name,
        public_key: record.public_key,
        addresses,
        port: record.port,
        session_port: record.session_port,
    })
}

fn record(device: &DiscoveredDevice) -> IpcDevice {
    IpcDevice {
        instance_name: format!("remembered-{}", device.device_id),
        device_id: device.device_id.clone(),
        device_name: device.device_name.clone(),
        public_key: device.public_key,
        addresses: device.addresses.iter().map(ToString::to_string).collect(),
        port: device.port,
        session_port: device.session_port,
        trusted: false,
    }
}

fn read_records(path: &Path) -> io::Result<Vec<IpcDevice>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(io::Error::other),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(error),
    }
}

pub(super) fn remember(device: &DiscoveredDevice) -> io::Result<()> {
    remember_at(&store_path()?, device)
}

fn remember_at(path: &Path, device: &DiscoveredDevice) -> io::Result<()> {
    let _guard = STORE_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let mut peers = read_records(path)?;
    let new = record(device);
    if peers.iter().any(|peer| peer == &new) {
        return Ok(());
    }
    peers.retain(|peer| peer.device_id != device.device_id);
    peers.push(new);
    // Do not allow manually added candidates to grow this local file forever.
    if peers.len() > 128 {
        peers.remove(0);
    }
    write_private_atomic(
        path,
        &serde_json::to_vec_pretty(&peers).map_err(io::Error::other)?,
    )
}

pub(super) fn restore(registry: &DiscoveryRegistry) {
    let result = store_path().and_then(|path| read_records(&path));
    match result {
        Ok(records) => {
            for record in records {
                match from_record(record) {
                    Ok(device) => registry.update_if_absent(device),
                    Err(error) => warn!(%error, "ignored invalid remembered peer"),
                }
            }
        }
        Err(error) => warn!(%error, "remembered peers could not be restored"),
    }
}

pub(super) async fn run(
    registry: Arc<DiscoveryRegistry>,
    identity: freesync_identity::DeviceIdentity,
    device_name: String,
    services: SessionServices,
) {
    let mut tick = tokio::time::interval(Duration::from_secs(3));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_attempt = HashMap::<String, Instant>::new();
    loop {
        tick.tick().await;
        if services.sessions.is_paused() {
            continue;
        }
        let peers = registry
            .devices
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let store = match TrustStore::default_path() {
            Ok(path) => TrustStore::new(path),
            Err(error) => {
                warn!(%error, "reconnect trust store unavailable");
                continue;
            }
        };
        for device in peers {
            if !store
                .is_trusted(&device.device_id, &device.public_key)
                .unwrap_or(false)
            {
                continue;
            }
            if let Err(error) = remember(&device) {
                warn!(%error, "remember peer failed");
            }
            if services.sessions.has_device(&device.device_id)
                || last_attempt
                    .get(&device.device_id)
                    .is_some_and(|at| at.elapsed() < Duration::from_secs(12))
            {
                continue;
            }
            last_attempt.insert(device.device_id.clone(), Instant::now());
            let identity = identity.clone();
            let name = device_name.clone();
            let services = services.clone();
            tokio::spawn(async move {
                // A short role-dependent delay lets the preferred initiator win
                // while still recovering when only one peer remembers an IP.
                if identity.device_id() > device.device_id {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
                if services.sessions.has_device(&device.device_id) {
                    return;
                }
                if let Err(error) = start_outgoing_session(
                    &device,
                    &identity,
                    &name,
                    services.core,
                    services.sessions,
                    services.clipboard_state,
                    services.file_offers,
                )
                .await
                {
                    warn!(peer=%device.device_id, %error, "automatic reconnect failed; will retry");
                }
            });
        }
        last_attempt.retain(|id, _| registry.get(id).is_some());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembered_candidates_survive_restart_without_granting_trust() {
        let identity = freesync_identity::DeviceIdentity::from_secret_bytes([72; 32]);
        let device = DiscoveredDevice {
            instance_name: "manual".into(),
            device_id: identity.device_id(),
            device_name: "Peer".into(),
            public_key: identity.public_key(),
            addresses: vec!["192.168.1.2".parse().unwrap()],
            port: 24800,
            session_port: 24801,
        };
        let dir = std::env::temp_dir().join(format!("freesync-remember-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("peers.json");
        remember_at(&path, &device).unwrap();
        remember_at(&path, &device).unwrap();
        let records = read_records(&path).unwrap();
        assert_eq!(records.len(), 1);
        assert!(!records[0].trusted);
        let restored = from_record(records.into_iter().next().unwrap()).unwrap();
        assert_eq!(restored.device_id, device.device_id);
        assert_eq!(restored.addresses, device.addresses);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn restoring_candidates_preserves_fresh_discovery_and_ignores_this_device() {
        let identity = freesync_identity::DeviceIdentity::from_secret_bytes([74; 32]);
        let fresh = DiscoveredDevice {
            instance_name: "resolved-current".into(),
            device_id: identity.device_id(),
            device_name: "Peer".into(),
            public_key: identity.public_key(),
            addresses: vec!["192.168.1.20".parse().unwrap()],
            port: 24800,
            session_port: 24801,
        };
        let mut remembered = fresh.clone();
        remembered.instance_name = "remembered-stale".into();
        remembered.addresses = vec!["192.168.1.2".parse().unwrap()];
        for restored_first in [true, false] {
            let registry = DiscoveryRegistry::new("local".into());
            if restored_first {
                registry.update_if_absent(remembered.clone());
            }
            registry.update(fresh.clone());
            registry.update_if_absent(remembered.clone());
            let current = registry.get(&fresh.device_id).unwrap();
            assert_eq!(current.addresses, fresh.addresses);
            assert_eq!(current.instance_name, fresh.instance_name);
        }
        let registry = DiscoveryRegistry::new(fresh.device_id.clone());
        registry.update_if_absent(remembered);
        assert!(registry.get(&fresh.device_id).is_none());
    }

    #[test]
    fn invalid_remembered_identity_is_rejected() {
        let identity = freesync_identity::DeviceIdentity::from_secret_bytes([73; 32]);
        let mut peer = record(&DiscoveredDevice {
            instance_name: "manual".into(),
            device_id: identity.device_id(),
            device_name: "Peer".into(),
            public_key: identity.public_key(),
            addresses: vec!["192.168.1.2".parse().unwrap()],
            port: 24800,
            session_port: 24801,
        });
        peer.device_id = "forged".into();
        assert!(from_record(peer).is_err());
    }
}
