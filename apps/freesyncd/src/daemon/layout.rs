use super::*;

pub(super) fn load(path: &Path) -> io::Result<ScreenLayout> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(ScreenLayout::default()),
        Err(error) => return Err(error),
    };
    let layout: ScreenLayout = serde_json::from_slice(&data).map_err(io::Error::other)?;
    layout.validate().map_err(io::Error::other)?;
    Ok(layout)
}

pub(super) fn save_and_replace(
    path: &Path,
    current: &Mutex<ScreenLayout>,
    next: ScreenLayout,
) -> io::Result<ScreenLayout> {
    next.validate().map_err(io::Error::other)?;
    let data = serde_json::to_vec_pretty(&next).map_err(io::Error::other)?;
    // Serialize durable updates with the in-memory replacement so concurrent
    // UI clients cannot leave disk and the active layout on different versions.
    let mut guard = current
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    freesync_config::write_private_atomic(path, &data)?;
    *guard = next.clone();
    Ok(next)
}

#[cfg(test)]
mod tests {
    use super::*;
    use freesync_protocol::LayoutDevice;

    fn example() -> ScreenLayout {
        ScreenLayout {
            devices: vec![LayoutDevice {
                device_id: "here".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                enabled: true,
            }],
        }
    }

    #[test]
    fn layout_survives_restart_and_failed_save_preserves_active_state() {
        let directory =
            std::env::temp_dir().join(format!("freesync-layout-{}", uuid::Uuid::new_v4()));
        let path = directory.join("screen-layout.json");
        assert_eq!(load(&path).unwrap(), ScreenLayout::default());
        let active = Mutex::new(ScreenLayout::default());
        save_and_replace(&path, &active, example()).unwrap();
        assert_eq!(load(&path).unwrap(), example());
        assert_eq!(*active.lock().unwrap(), example());
        let bad_path = path.join("cannot-be-a-child-of-file");
        assert!(save_and_replace(&bad_path, &active, ScreenLayout::default()).is_err());
        assert_eq!(*active.lock().unwrap(), example());
        assert_eq!(load(&path).unwrap(), example());
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn malformed_or_invalid_saved_layout_is_never_accepted() {
        let directory =
            std::env::temp_dir().join(format!("freesync-invalid-layout-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("screen-layout.json");
        for contents in ["{broken".to_owned(), {
            let mut next = example();
            next.devices[0].width = 0;
            serde_json::to_string(&next).unwrap()
        }] {
            std::fs::write(&path, &contents).unwrap();
            assert!(load(&path).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
        }
        std::fs::remove_dir_all(directory).unwrap();
    }
}
