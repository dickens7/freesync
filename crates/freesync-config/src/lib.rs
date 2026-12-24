use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

const CONFIG_FILE_NAME: &str = "config.json";
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default = "default_device_name")]
    pub device_name: String,
    #[serde(default = "default_log_filter")]
    pub log_filter: String,
    #[serde(default = "default_pairing_port")]
    pub pairing_port: u16,
    #[serde(default = "default_session_port")]
    pub session_port: u16,
    #[serde(default)]
    pub sharing_paused: bool,
}

impl AppConfig {
    pub fn validate(&self) -> io::Result<()> {
        let trimmed = self.device_name.trim();
        if trimmed.is_empty() || trimmed.len() > 63 || trimmed.chars().any(char::is_control) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "device_name must be 1..=63 non-control bytes",
            ));
        }
        if self.pairing_port == 0 || self.session_port == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "pairing_port and session_port must be non-zero",
            ));
        }
        if self.pairing_port == self.session_port {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "pairing_port and session_port must be distinct",
            ));
        }
        Ok(())
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            device_name: default_device_name(),
            log_filter: default_log_filter(),
            pairing_port: default_pairing_port(),
            session_port: default_session_port(),
            sharing_paused: false,
        }
    }
}

pub fn load_or_create() -> io::Result<AppConfig> {
    let path = config_path()?;
    match fs::read(&path) {
        Ok(data) => {
            let config: AppConfig = serde_json::from_slice(&data).map_err(io::Error::other)?;
            config.validate()?;
            Ok(config)
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let config = AppConfig::default();
            save(&config)?;
            Ok(config)
        }
        Err(error) => Err(error),
    }
}

pub fn save(config: &AppConfig) -> io::Result<()> {
    config.validate()?;
    let path = config_path()?;
    let data = serde_json::to_vec_pretty(config).map_err(io::Error::other)?;
    write_private_atomic(&path, &data)
}

pub fn config_path() -> io::Result<PathBuf> {
    Ok(config_root()?.join(CONFIG_FILE_NAME))
}

pub fn screen_layout_path() -> io::Result<PathBuf> {
    Ok(config_root()?.join("screen-layout.json"))
}

pub fn log_dir() -> io::Result<PathBuf> {
    if let Some(path) = non_empty_env_path("FREESYNC_LOG_DIR") {
        return Ok(path);
    }
    Ok(project_dirs()?.data_dir().join("logs"))
}

fn config_root() -> io::Result<PathBuf> {
    if let Some(path) = non_empty_env_path("FREESYNC_CONFIG_DIR") {
        return Ok(path);
    }
    Ok(project_dirs()?.config_dir().to_owned())
}

fn non_empty_env_path(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
}

fn project_dirs() -> io::Result<ProjectDirs> {
    ProjectDirs::from("com", "FreeSync", "FreeSync")
        .ok_or_else(|| io::Error::other("unable to determine platform config directory"))
}

fn default_device_name() -> String {
    let candidate = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .map(|name| {
            name.trim()
                .chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
        })
        .filter(|name| !name.is_empty());
    let Some(mut name) = candidate else {
        return "FreeSync Device".to_owned();
    };
    while name.len() > 63 {
        name.pop();
    }
    if name.trim().is_empty() {
        "FreeSync Device".to_owned()
    } else {
        name
    }
}

fn default_log_filter() -> String {
    "info".to_owned()
}

pub const DEFAULT_PAIRING_PORT: u16 = 24800;
pub const DEFAULT_SESSION_PORT: u16 = 24801;

fn default_pairing_port() -> u16 {
    DEFAULT_PAIRING_PORT
}

fn default_session_port() -> u16 {
    DEFAULT_SESSION_PORT
}

pub fn write_private_atomic(path: &Path, data: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .ok_or_else(|| io::Error::other("target path has no parent"))?;
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("freesync");
    let pid = std::process::id();
    for _ in 0..32 {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temporary_path = parent.join(format!(".{file_name}.{pid}.{counter}.tmp"));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&temporary_path) {
            Ok(mut file) => {
                let write_result = file.write_all(data).and_then(|()| file.sync_all());
                drop(file);
                if let Err(error) = write_result {
                    let _ = fs::remove_file(&temporary_path);
                    return Err(error);
                }
                if let Err(error) = fs::rename(&temporary_path, path) {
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
        "unable to allocate unique temporary file",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_validation_rejects_bad_ports_and_names() {
        let mut cfg = AppConfig::default();
        assert!(cfg.validate().is_ok());

        cfg.pairing_port = 0;
        assert!(cfg.validate().is_err());

        cfg.pairing_port = 24801;
        cfg.session_port = 24801;
        assert!(cfg.validate().is_err());

        cfg.pairing_port = 24800;
        cfg.device_name = "   ".to_owned();
        assert!(cfg.validate().is_err());

        cfg.device_name = "a".repeat(64);
        assert!(cfg.validate().is_err());
    }

    #[test]
    fn write_private_atomic_creates_0600_file_and_replaces_existing() {
        let dir =
            std::env::temp_dir().join(format!("freesync-config-atomic-{}", std::process::id()));
        let path = dir.join("test.json");
        let _ = fs::remove_dir_all(&dir);
        write_private_atomic(&path, b"first").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        write_private_atomic(&path, b"second").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second");
        let _ = fs::remove_dir_all(&dir);
    }
}
