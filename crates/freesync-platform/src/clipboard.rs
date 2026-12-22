use crate::PlatformResult;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardContent {
    Text(String),
    Image {
        mime_type: String,
        data: Vec<u8>,
    },
    ImageFile {
        mime_type: String,
        path: PathBuf,
        size: u64,
    },
    Files(Vec<ClipboardFile>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClipboardFile {
    pub path: PathBuf,
    pub name: String,
    pub size: u64,
}

pub trait ClipboardAdapter: Send + Sync {
    /// An inexpensive system change counter. None falls back to content comparison.
    fn revision(&self) -> Option<isize> {
        None
    }

    fn read(&self) -> PlatformResult<Option<ClipboardContent>>;
    fn write(&self, content: ClipboardContent) -> PlatformResult<()>;

    /// Write an image directly from a completed transfer file. Native
    /// adapters can stream this into the system clipboard without loading the
    /// whole image into the daemon heap. The default keeps mock and future
    /// platforms compatible while they adopt the streaming path.
    fn write_image_file(&self, mime_type: &str, path: &Path) -> PlatformResult<()> {
        self.write(ClipboardContent::Image {
            mime_type: mime_type.to_owned(),
            data: fs::read(path)?,
        })
    }

    fn clear(&self) -> PlatformResult<()>;
}
