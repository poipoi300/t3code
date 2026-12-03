//! Classify file-manager paths without opening or reading their contents.

use std::{
    fs::{File, OpenOptions},
    io::{self, Read},
    path::{Path, PathBuf},
};

use t3_client::{
    platform::{HostResource, PlatformError},
    view_logic::shell::sidebar::chrome::{DroppedFolder, SidebarDrop},
};

/// Call on a blocking executor. An extension or a trailing slash is no substitute for metadata.
pub fn classify_local_drop(uris: &[String]) -> SidebarDrop {
    let mut drop = SidebarDrop::default();
    for uri in uris {
        let Some(path) = local_path(uri) else {
            continue;
        };
        let name = path
            .file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned();
        if std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_dir()) {
            drop.folders.push(DroppedFolder {
                path: path.to_str().map(str::to_owned),
                name,
            });
        } else {
            drop.files.push(HostResource {
                handle: uri.clone(),
                name,
                mime: String::new(),
            });
        }
    }
    drop
}

fn local_path(uri: &str) -> Option<PathBuf> {
    let url = url::Url::parse(uri).ok()?;
    if !is_local_file_url(&url) {
        return None;
    }
    url.to_file_path().ok()
}

fn is_local_file_url(url: &url::Url) -> bool {
    url.scheme() == "file" && url.host_str().is_none_or(|host| host == "localhost")
}

fn open_drop(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A file switched for a FIFO after classification must not block the reader.
        options.custom_flags(nix::libc::O_NONBLOCK | nix::libc::O_NOCTTY);
    }
    options.open(path)
}

/// The caller supplies only URIs received from the native file-manager drop event.
pub fn read_dropped_file(uri: &str, max_bytes: u64) -> Result<Vec<u8>, PlatformError> {
    let path =
        local_path(uri).ok_or_else(|| PlatformError::Denied("not a local drop path".into()))?;
    read_drop_path(&path, max_bytes, open_drop)
}

fn read_drop_path(
    path: &Path,
    max_bytes: u64,
    open: impl FnOnce(&Path) -> io::Result<File>,
) -> Result<Vec<u8>, PlatformError> {
    let not_a_file = || PlatformError::Denied("drop path is not a regular file".into());
    if !std::fs::metadata(path).map_err(unreadable)?.is_file() {
        return Err(not_a_file());
    }
    let file = open(path).map_err(unreadable)?;
    let metadata = file.metadata().map_err(unreadable)?;
    if !metadata.is_file() {
        return Err(not_a_file());
    }
    if metadata.len() > max_bytes {
        return Err(PlatformError::TooLarge);
    }
    read_bounded(file, max_bytes)
}

fn unreadable(_: io::Error) -> PlatformError {
    PlatformError::InvalidData("could not read dropped file".into())
}

fn read_bounded(source: impl Read, max_bytes: u64) -> Result<Vec<u8>, PlatformError> {
    let mut bytes = Vec::new();
    source
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(unreadable)?;
    if bytes.len() as u64 > max_bytes {
        return Err(PlatformError::TooLarge);
    }
    Ok(bytes)
}

pub fn operating_system() -> t3_contracts::environment::ExecutionEnvironmentPlatformOs {
    use t3_contracts::environment::ExecutionEnvironmentPlatformOs as Os;
    match std::env::consts::OS {
        "linux" => Os::Linux,
        "macos" => Os::Darwin,
        "windows" => Os::Windows,
        _ => Os::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lane_33_dropped_paths_use_metadata_and_keep_encoded_names() {
        let root = tempfile::tempdir().expect("drop fixture");
        let file = root.path().join("no extension + note&part");
        let folder = root.path().join("folder.txt");
        std::fs::write(&file, b"local file").expect("fixture file");
        std::fs::create_dir(&folder).expect("fixture folder");
        let file_uri = url::Url::from_file_path(&file)
            .expect("file URI")
            .to_string();
        let folder_uri = url::Url::from_file_path(&folder)
            .expect("folder URI")
            .to_string();
        let dropped = classify_local_drop(&[
            file_uri.clone(),
            folder_uri,
            "https://localhost/ignored".into(),
        ]);
        assert_eq!(dropped.files.len(), 1);
        assert_eq!(dropped.files[0].handle, file_uri);
        assert_eq!(dropped.files[0].name, "no extension + note&part");
        assert_eq!(
            read_dropped_file(&file_uri, 10).expect("read native drop"),
            b"local file"
        );
        assert!(matches!(
            read_dropped_file(&file_uri, 5),
            Err(PlatformError::TooLarge)
        ));
        assert!(read_dropped_file("https://localhost/ignored", 10).is_err());
        assert_eq!(dropped.folders.len(), 1);
        assert_eq!(dropped.folders[0].name, "folder.txt");
        assert_eq!(dropped.folders[0].path.as_deref(), folder.to_str());
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_tests {
    use super::*;
    use std::{
        io::{Seek, Write},
        os::{
            fd::AsRawFd,
            unix::{ffi::OsStrExt, fs::symlink},
        },
    };

    fn uri(path: &Path) -> String {
        url::Url::from_file_path(path)
            .expect("file URI")
            .to_string()
    }

    #[test]
    fn lane_33_drop_open_is_nonblocking_even_if_a_file_becomes_a_fifo() {
        let root = tempfile::tempdir().expect("drop fixtures");
        let path = root.path().join("attachment.txt");
        std::fs::write(&path, b"regular").expect("drop file");
        let uri = uri(&path);
        assert_eq!(
            classify_local_drop(std::slice::from_ref(&uri)).files.len(),
            1
        );
        let opened = open_drop(&path).expect("open regular path");
        let fdinfo = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", opened.as_raw_fd()))
            .expect("kernel file status");
        let flags = fdinfo
            .lines()
            .find_map(|line| line.strip_prefix("flags:\t"))
            .and_then(|flags| u32::from_str_radix(flags, 8).ok())
            .expect("open flags");
        assert_ne!(
            flags & nix::libc::O_NONBLOCK as u32,
            0,
            "a swapped FIFO must not block open"
        );
        let swapped = read_drop_path(&path, 10, |path| {
            std::fs::remove_file(path).expect("remove regular file");
            make_fifo(path);
            open_drop(path)
        });
        assert!(matches!(swapped, Err(PlatformError::Denied(_))));
    }

    #[test]
    fn lane_33_drop_rechecks_the_opened_file_type() {
        let root = tempfile::tempdir().expect("drop fixtures");
        let path = root.path().join("attachment.txt");
        let uri = uri(&path);
        std::fs::write(&path, b"attachment").expect("regular file");
        assert_eq!(
            classify_local_drop(std::slice::from_ref(&uri)).files.len(),
            1
        );
        std::fs::remove_file(&path).expect("file vanished");
        assert!(matches!(
            read_dropped_file(&uri, 10),
            Err(PlatformError::InvalidData(_))
        ));
        std::fs::write(&path, b"attachment").expect("regular file");
        let swapped = read_drop_path(&path, 10, |path| {
            std::fs::remove_file(path).expect("remove regular file");
            symlink("/dev/zero", path).expect("replace with device symlink");
            open_drop(path)
        });
        assert!(matches!(swapped, Err(PlatformError::Denied(_))));
    }

    #[test]
    fn lane_33_drop_does_not_open_known_non_regular_paths() {
        let root = tempfile::tempdir().expect("drop fixtures");
        let device = root.path().join("device");
        symlink("/dev/null", &device).expect("device symlink");
        let dropped = read_drop_path(&device, 10, |_| panic!("known device was opened"));
        assert!(matches!(dropped, Err(PlatformError::Denied(_))));
    }

    #[test]
    fn lane_33_drop_enforces_the_limit_after_initial_stat() {
        let root = tempfile::tempdir().expect("drop fixtures");
        let path = root.path().join("growing.log");
        std::fs::write(&path, b"12345").expect("small file");
        let mut read = open_drop(&path).expect("open local file");
        let limit = 10;
        assert!(read.metadata().expect("stat before growth").len() < limit);
        OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open writer")
            .write_all(b"6789abcdef")
            .expect("grow beyond the limit");
        assert!(matches!(
            read_bounded(&mut read, limit),
            Err(PlatformError::TooLarge)
        ));
        assert_eq!(read.stream_position().expect("consumed bytes"), limit + 1);
    }

    #[test]
    fn lane_33_drop_rejects_a_non_local_uri_authority() {
        let root = tempfile::tempdir().expect("drop fixtures");
        let path = root.path().join("attachment.txt");
        std::fs::write(&path, b"fixture").expect("local file");
        let local = uri(&path);
        let remote = local.replacen("file://", "file://otherhost", 1);
        assert!(!is_local_file_url(
            &url::Url::parse(&remote).expect("remote file URL")
        ));
        assert!(
            classify_local_drop(std::slice::from_ref(&remote))
                .files
                .is_empty()
        );
        assert!(matches!(
            read_dropped_file(&remote, 20),
            Err(PlatformError::Denied(_))
        ));
        assert!(is_local_file_url(
            &url::Url::parse(&local.replacen("file://", "file://localhost", 1))
                .expect("localhost file URL")
        ));
    }

    #[test]
    fn lane_33_drop_classifies_unreadable_items_for_notices() {
        let root = tempfile::tempdir().expect("drop fixtures");
        let pipe = root.path().join("pipe");
        make_fifo(&pipe);
        let missing = root.path().join("missing.txt");
        let broken = root.path().join("broken");
        let looping = root.path().join("looping");
        let device = root.path().join("device");
        symlink(&missing, &broken).expect("broken link");
        symlink(&looping, &looping).expect("looping link");
        symlink("/dev/null", &device).expect("device link");
        let non_utf8 = root
            .path()
            .join(std::ffi::OsStr::from_bytes(b"bad-\xff-folder"));
        std::fs::create_dir(&non_utf8).expect("non-UTF-8 folder");
        let dropped = classify_local_drop(&[
            uri(&pipe),
            uri(&broken),
            uri(&looping),
            uri(&device),
            uri(&non_utf8),
        ]);
        assert_eq!(
            dropped
                .files
                .iter()
                .map(|file| file.name.as_str())
                .collect::<Vec<_>>(),
            ["pipe", "broken", "looping", "device"]
        );
        assert_eq!(dropped.folders.len(), 1);
        assert_eq!(dropped.folders[0].name, "bad-\u{fffd}-folder");
        assert_eq!(dropped.folders[0].path, None);
    }

    fn make_fifo(path: &Path) {
        assert!(
            std::process::Command::new("mkfifo")
                .arg(path)
                .status()
                .expect("mkfifo")
                .success()
        );
    }
}
