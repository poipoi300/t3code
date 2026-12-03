//! Classify file-manager paths without opening or reading their contents.

use std::{fs::OpenOptions, io::Read, path::PathBuf};

use t3_client::{
    platform::PlatformError,
    thread_views::composer::attachment_intake::resource_from_uri,
    view_logic::shell::sidebar::chrome::{DroppedFolder, SidebarDrop},
};

/// Call on a blocking executor. An extension or a trailing slash is no substitute for metadata.
pub fn classify_local_drop(uris: &[String]) -> SidebarDrop {
    let mut drop = SidebarDrop::default();
    for uri in uris {
        let Some(path) = local_path(uri) else {
            continue;
        };
        match std::fs::metadata(&path) {
            Ok(metadata) if metadata.is_dir() => {
                if let Some(path_text) = path.to_str() {
                    let name = path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or(path_text);
                    drop.folders.push(DroppedFolder {
                        path: path_text.into(),
                        name: name.into(),
                    });
                }
            }
            Ok(metadata) if metadata.is_file() => drop.files.extend(resource_from_uri(uri)),
            _ => {}
        }
    }
    drop
}

fn local_path(uri: &str) -> Option<PathBuf> {
    let url = url::Url::parse(uri).ok()?;
    (url.scheme() == "file" && url.host_str().is_none_or(|host| host == "localhost"))
        .then(|| url.to_file_path().ok())
        .flatten()
}

/// The caller supplies only URIs received from the native file-manager drop event.
pub fn read_dropped_file(uri: &str, max_bytes: u64) -> Result<Vec<u8>, PlatformError> {
    let path =
        local_path(uri).ok_or_else(|| PlatformError::Denied("not a local drop path".into()))?;
    let unreadable = |_| PlatformError::InvalidData("could not read dropped file".into());
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A file switched for a FIFO after classification must not block the reader.
        options.custom_flags(nix::libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(unreadable)?;
    let metadata = file.metadata().map_err(unreadable)?;
    if !metadata.is_file() {
        return Err(PlatformError::Denied(
            "drop path is not a regular file".into(),
        ));
    }
    if metadata.len() > max_bytes {
        return Err(PlatformError::TooLarge);
    }
    let mut bytes = Vec::new();
    file.take(max_bytes.saturating_add(1))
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
        let file = root.path().join("no extension + note");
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
        assert_eq!(dropped.files[0].name, "no extension + note");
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
        assert_eq!(
            dropped.folders[0].path,
            folder.to_str().expect("fixture path")
        );
    }
}
