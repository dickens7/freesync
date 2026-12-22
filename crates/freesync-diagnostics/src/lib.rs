use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

use tracing_subscriber::EnvFilter;

const MAX_LOG_FILE_BYTES: u64 = 16 * 1024 * 1024;

pub fn init_file_logging(log_dir: &Path, filter: &str) -> io::Result<PathBuf> {
    let (log_path, log_file) = match open_log_file(log_dir) {
        Ok(result) => result,
        Err(primary_error) => {
            let fallback_dir = fallback_log_dir();
            open_log_file(&fallback_dir).map_err(|fallback_error| {
                io::Error::other(format!(
                    "unable to open primary log ({primary_error}) or fallback log ({fallback_error})"
                ))
            })?
        }
    };
    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(filter));

    tracing_subscriber::fmt()
        .with_env_filter(env_filter)
        .with_ansi(false)
        .with_writer(log_file)
        .try_init()
        .map_err(io::Error::other)?;

    Ok(log_path)
}

fn fallback_log_dir() -> PathBuf {
    let user_scope = std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .map(|name| {
            name.chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
                .collect::<String>()
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("pid-{}", std::process::id()));
    std::env::temp_dir()
        .join(format!("FreeSync-{user_scope}"))
        .join("logs")
}

fn open_log_file(log_dir: &Path) -> io::Result<(PathBuf, std::fs::File)> {
    fs::create_dir_all(log_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(log_dir, fs::Permissions::from_mode(0o700));
    }
    let log_path = log_dir.join("freesyncd.log");
    if let Ok(meta) = fs::symlink_metadata(&log_path) {
        if meta.file_type().is_symlink() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing to open symlinked log file",
            ));
        }
        if meta.len() > MAX_LOG_FILE_BYTES {
            let rotated = log_dir.join("freesyncd.log.1");
            let _ = fs::rename(&log_path, &rotated);
        }
    }
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let log_file = options.open(&log_path)?;
    Ok((log_path, log_file))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_log_file_rotates_oversized_log_and_sets_private_mode() {
        let dir = std::env::temp_dir().join(format!("freesync-diag-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("freesyncd.log");
        let file = fs::File::create(&path).unwrap();
        file.set_len(MAX_LOG_FILE_BYTES + 1).unwrap();
        drop(file);

        let (opened, _) = open_log_file(&dir).unwrap();
        assert_eq!(opened, path);
        assert!(dir.join("freesyncd.log.1").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&opened).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
