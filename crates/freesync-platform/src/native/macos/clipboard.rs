use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use objc2::{
    rc::{Retained, autoreleasepool},
    runtime::ProtocolObject,
};
use objc2_app_kit::{NSPasteboard, NSPasteboardWriting};
use objc2_foundation::{NSArray, NSData, NSDataReadingOptions, NSString, NSURL, ns_string};

use super::MacClipboardAdapter;
use crate::{ClipboardAdapter, ClipboardContent, ClipboardFile, PlatformError, PlatformResult};

impl ClipboardAdapter for MacClipboardAdapter {
    fn revision(&self) -> Option<isize> {
        autoreleasepool(|_| Some(NSPasteboard::generalPasteboard().changeCount()))
    }

    fn read(&self) -> PlatformResult<Option<ClipboardContent>> {
        autoreleasepool(|_| read_board(&NSPasteboard::generalPasteboard()))
    }

    fn write(&self, content: ClipboardContent) -> PlatformResult<()> {
        autoreleasepool(|_| {
            let board = NSPasteboard::generalPasteboard();
            match content {
                ClipboardContent::Text(text) => {
                    let text = NSString::from_str(&text);
                    board.clearContents();
                    written(board.setString_forType(&text, ns_string!("public.utf8-plain-text")))
                }
                ClipboardContent::Image { mime_type, data } => {
                    write_image(&board, &mime_type, &NSData::with_bytes(&data))
                }
                ClipboardContent::ImageFile {
                    mime_type, path, ..
                } => write_image_file(&board, &mime_type, &path),
                ClipboardContent::Files(files) => write_files(&board, &files),
            }
        })
    }

    fn write_image_file(&self, mime_type: &str, path: &Path) -> PlatformResult<()> {
        autoreleasepool(|_| write_image_file(&NSPasteboard::generalPasteboard(), mime_type, path))
    }

    fn clear(&self) -> PlatformResult<()> {
        autoreleasepool(|_| {
            NSPasteboard::generalPasteboard().clearContents();
            Ok(())
        })
    }
}

fn read_board(board: &NSPasteboard) -> PlatformResult<Option<ClipboardContent>> {
    if let Some(items) = board.pasteboardItems() {
        let files: Vec<_> = (0..items.count())
            .filter_map(|i| {
                items
                    .objectAtIndex(i)
                    .stringForType(ns_string!("public.file-url"))
            })
            .filter_map(|url| clipboard_file(&url))
            .collect();
        if !files.is_empty() {
            return Ok(Some(ClipboardContent::Files(files)));
        }
    }
    for mime in ["image/png", "image/tiff"] {
        if let Some(data) = board.dataForType(image_type(mime)?)
            && let Some(snapshot) = snapshot_image(mime, &data)?
        {
            return Ok(Some(snapshot));
        }
    }
    Ok(board
        .stringForType(ns_string!("public.utf8-plain-text"))
        .filter(|text| !text.is_empty())
        .map(|text| ClipboardContent::Text(text.to_string())))
}

fn written(ok: bool) -> PlatformResult<()> {
    if ok {
        Ok(())
    } else {
        Err(PlatformError::Unsupported(
            "macOS clipboard write failed".into(),
        ))
    }
}

fn file_url(path: &Path) -> PlatformResult<Retained<NSURL>> {
    NSURL::from_file_path(path)
        .ok_or_else(|| PlatformError::Unsupported("invalid macOS file URL".into()))
}

fn clipboard_file(value: &NSString) -> Option<ClipboardFile> {
    let url = NSURL::URLWithString(value)?;
    if !url.isFileURL()
        || url
            .host()
            .is_some_and(|host| !host.is_empty() && host.to_string() != "localhost")
    {
        return None;
    }
    let path = url.to_file_path()?;
    if !path.is_absolute() {
        return None;
    }
    let metadata = fs::metadata(&path).ok()?;
    let name = path.file_name()?.to_str()?.to_owned();
    Some(ClipboardFile {
        path,
        name,
        size: if metadata.is_file() {
            metadata.len()
        } else {
            0
        },
    })
}

fn write_files(board: &NSPasteboard, files: &[ClipboardFile]) -> PlatformResult<()> {
    if files.is_empty() {
        return Err(PlatformError::Unsupported(
            "macOS file clipboard cannot be empty".into(),
        ));
    }
    let urls: Vec<_> = files
        .iter()
        .map(|file| {
            file_url(&file.path).map(ProtocolObject::<dyn NSPasteboardWriting>::from_retained)
        })
        .collect::<PlatformResult<_>>()?;
    let items = NSArray::from_retained_slice(&urls);
    board.clearContents();
    written(board.writeObjects(&items))
}

fn image_type(mime: &str) -> PlatformResult<&'static NSString> {
    match mime {
        "image/png" => Ok(ns_string!("public.png")),
        "image/tiff" => Ok(ns_string!("public.tiff")),
        _ => Err(PlatformError::Unsupported(
            "unsupported macOS image MIME type".into(),
        )),
    }
}

fn write_image_file(board: &NSPasteboard, mime: &str, path: &Path) -> PlatformResult<()> {
    let url = file_url(path)?;
    let data =
        NSData::dataWithContentsOfURL_options_error(&url, NSDataReadingOptions::MappedIfSafe)
            .map_err(|_| {
                PlatformError::Unsupported("cannot open macOS clipboard image file".into())
            })?;
    write_image(board, mime, &data)
}

fn write_image(board: &NSPasteboard, mime: &str, data: &NSData) -> PlatformResult<()> {
    let image_type = image_type(mime)?;
    board.clearContents();
    written(board.setData_forType(Some(data), image_type))
}

fn reserve_snapshot() -> PlatformResult<PathBuf> {
    let directory = std::env::temp_dir().join("freesync-clipboard-images");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&directory)?;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|error| PlatformError::Unsupported(error.to_string()))?
        .as_nanos();
    for attempt in 0..100u32 {
        let path = directory.join(format!("image-{}-{now}-{attempt}.part", std::process::id()));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(_) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error.into()),
        }
    }
    Err(PlatformError::Unsupported(
        "could not allocate macOS clipboard image file".into(),
    ))
}

// AppKit provides NSData. Write it directly to the reserved private file, never
// a Rust byte vector. Only the header is read back before transferring ownership.
fn snapshot_image(mime: &str, data: &NSData) -> PlatformResult<Option<ClipboardContent>> {
    let path = reserve_snapshot()?;
    let result = save_snapshot(&path, mime, data);
    if !matches!(result, Ok(Some(_))) {
        let _ = fs::remove_file(&path);
    }
    result
}

fn save_snapshot(
    path: &Path,
    mime: &str,
    data: &NSData,
) -> PlatformResult<Option<ClipboardContent>> {
    let url = file_url(path)?;
    if !data.writeToURL_atomically(&url, false) {
        return Err(PlatformError::Unsupported(
            "cannot save macOS clipboard image".into(),
        ));
    }
    let mut file = File::open(path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))?;
    let size = file.metadata()?.len();
    if size != data.len() as u64 {
        return Err(PlatformError::Unsupported(
            "incomplete macOS clipboard image".into(),
        ));
    }
    let mut header = [0u8; 8];
    let count = file.read(&mut header)?;
    let valid = match mime {
        "image/png" => &header[..count] == b"\x89PNG\r\n\x1a\n",
        "image/tiff" => {
            header[..count].starts_with(b"II*\0") || header[..count].starts_with(b"MM\0*")
        }
        _ => false,
    };
    if !valid {
        return Ok(None);
    }
    Ok(Some(ClipboardContent::ImageFile {
        mime_type: mime.to_owned(),
        path: path.to_owned(),
        size,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_image_snapshots_round_trip_as_private_file_references() {
        autoreleasepool(|_| {
            for (mime, bytes) in [
                ("image/png", &b"\x89PNG\r\n\x1a\nfixture"[..]),
                ("image/tiff", &b"II*\0fixture"[..]),
                ("image/tiff", &b"MM\0*fixture"[..]),
            ] {
                let image = snapshot_image(mime, &NSData::with_bytes(bytes)).unwrap();
                let Some(ClipboardContent::ImageFile {
                    path,
                    size,
                    mime_type,
                }) = image
                else {
                    panic!("snapshot did not return a file reference");
                };
                assert_eq!(size, bytes.len() as u64);
                assert_eq!(mime_type, mime);
                assert_eq!(
                    fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                    0o600
                );
                let url = file_url(&path).unwrap();
                let mapped = NSData::dataWithContentsOfURL_options_error(
                    &url,
                    NSDataReadingOptions::MappedIfSafe,
                )
                .unwrap();
                assert_eq!(mapped.len(), bytes.len());
                let file = clipboard_file(&url.absoluteString().unwrap()).unwrap();
                fs::remove_file(&path).unwrap();
                assert_eq!(file.path, path);
                assert_eq!(file.size, size);
            }
        })
    }

    #[test]
    fn rejects_mismatched_images_and_non_file_references() {
        autoreleasepool(|_| {
            assert!(
                snapshot_image("image/png", &NSData::with_bytes(b"II*\0"))
                    .unwrap()
                    .is_none()
            );
            assert!(
                snapshot_image("image/tiff", &NSData::with_bytes(b"II"))
                    .unwrap()
                    .is_none()
            );
            assert!(image_type("text/plain").is_err());
            assert!(clipboard_file(ns_string!("https://example.com/")).is_none());
            assert!(clipboard_file(ns_string!("/tmp")).is_none());
            assert!(clipboard_file(ns_string!("file://example.com/tmp")).is_none());
        })
    }
}
