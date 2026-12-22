use std::path::{Path, PathBuf};

use crate::PlatformResult;

pub trait FilesystemAdapter: Send + Sync {
    fn default_transfer_directory(&self) -> PlatformResult<PathBuf>;
    fn create_directory(&self, path: &Path) -> PlatformResult<()>;
    fn write_file(&self, path: &Path, contents: &[u8]) -> PlatformResult<()>;
}
