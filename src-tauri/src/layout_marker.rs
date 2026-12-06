//! ADR-0055 downgrade guard. A missing marker denotes the original layout.
use std::fs::OpenOptions;
use std::io::{ErrorKind, Read};
use std::path::Path;

use crate::storage_roots::StorageRootError;

pub(crate) const SUPPORTED_LAYOUT_VERSION: u32 = 1;
const MAX_MARKER_BYTES: u64 = 4096;

#[derive(serde::Deserialize)]
struct Marker {
    version: u32,
}

pub(crate) fn read_version(root: &Path) -> Result<u32, StorageRootError> {
    use StorageRootError::LayoutMarkerRefused;

    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0);
    }

    let file = match options.open(root.join("layout.json")) {
        Ok(file) => file,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(1),
        Err(_) => return Err(LayoutMarkerRefused),
    };
    let metadata = file.metadata().map_err(|_| LayoutMarkerRefused)?;
    if !metadata.is_file()
        || crate::sessions::is_reparse_point(&metadata)
        || metadata.len() > MAX_MARKER_BYTES
    {
        return Err(LayoutMarkerRefused);
    }
    let mut bytes = Vec::new();
    file.take(MAX_MARKER_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| LayoutMarkerRefused)?;
    // Serde also accepts positional arrays for structs. The marker is an object.
    if bytes.len() as u64 > MAX_MARKER_BYTES || !bytes.trim_ascii_start().starts_with(b"{") {
        return Err(LayoutMarkerRefused);
    }
    let marker: Marker = serde_json::from_slice(&bytes).map_err(|_| LayoutMarkerRefused)?;
    match marker.version {
        SUPPORTED_LAYOUT_VERSION => Ok(marker.version),
        _ => Err(LayoutMarkerRefused),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn absent_and_explicit_v1_are_read_without_creating_or_rewriting_anything() {
        crate::user_data::in_private_test_process(|| {
            let root = crate::storage_roots::data_root().unwrap().join("new");
            assert_eq!(read_version(&root), Ok(1));
            assert!(!root.exists());
            fs::create_dir(&root).unwrap();
            assert_eq!(read_version(&root), Ok(1));
            assert_eq!(fs::read_dir(&root).unwrap().count(), 0);

            let mut bytes = br#" {"version": 1} "#.to_vec();
            bytes.resize(MAX_MARKER_BYTES as usize, b' ');
            fs::write(root.join("layout.json"), &bytes).unwrap();
            assert_eq!(read_version(&root), Ok(1));
            assert_eq!(fs::read(root.join("layout.json")).unwrap(), bytes);
            assert_eq!(fs::read_dir(root).unwrap().count(), 1);
        });
    }

    #[test]
    #[cfg(any(unix, windows))]
    #[cfg_attr(
        all(windows, not(audiograph_github_actions)),
        ignore = "Windows symlink creation requires privilege or Developer Mode"
    )]
    fn both_dangling_and_readable_symlinks_are_refused() {
        let root = crate::storage_roots::test_root::process_root().join("layout-marker-symlinks");
        fs::create_dir(&root).unwrap();
        let target = root.join("target");
        #[cfg(unix)]
        use std::os::unix::fs::symlink;
        #[cfg(windows)]
        use std::os::windows::fs::symlink_file as symlink;
        symlink(&target, root.join("layout.json")).unwrap();
        assert_eq!(
            read_version(&root),
            Err(StorageRootError::LayoutMarkerRefused)
        );
        fs::write(target, br#"{"version":1}"#).unwrap();
        assert_eq!(
            read_version(&root),
            Err(StorageRootError::LayoutMarkerRefused)
        );
    }

    #[test]
    #[cfg(windows)]
    fn unreadable_marker_reports_the_same_code() {
        use std::os::windows::fs::OpenOptionsExt;
        crate::user_data::in_private_test_process(|| {
            let root = crate::storage_roots::data_root().unwrap();
            let _held = OpenOptions::new()
                .write(true)
                .create_new(true)
                .share_mode(0)
                .open(root.join("layout.json"))
                .unwrap();
            assert_eq!(
                read_version(&root),
                Err(StorageRootError::LayoutMarkerRefused)
            );
            assert_eq!(fs::read_dir(root).unwrap().count(), 1);
        });
    }
}
