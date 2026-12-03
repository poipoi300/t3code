//! Port of McpAppFrame.tsx `downloadFile`: an app's files are saved only after the reader says
//! yes, each at most 25 MiB. TS hands each file to the browser (`saveBlob`), which names it
//! safely, never overwrites without asking and never opens it. A native save does those itself:
//! [`safe_file_name`] is the name the save dialog suggests, and [`write_new_file`] writes only the
//! path the reader chose there.

use serde_json::Value;

use super::{AppDownload, AppFailure, mcp_resource_bytes};
use crate::thread_views::embedded_content::MAX_DOWNLOAD_BYTES;

/// Rust only. TS bounds a request's files only by its 256 KiB message; a native save asks where
/// to put each file, so one request asks at most this many times.
pub const MAX_DOWNLOAD_FILES: usize = 16;
/// Rust only: the most one request saves in all, four whole files. TS hands each file to the
/// browser's download list; here each is held in memory and written in turn, so a request of
/// sixteen 25 MiB files is refused part-way rather than costing 400 MiB.
pub const MAX_DOWNLOAD_TOTAL_BYTES: usize = 4 * MAX_DOWNLOAD_BYTES;
/// The longest file name most Linux file systems take (`NAME_MAX`), in UTF-8 bytes.
pub const MAX_SAVED_NAME_BYTES: usize = 255;

/// One file ready to save.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadBytes {
    pub name: String,
    pub mime_type: String,
    pub bytes: Vec<u8>,
}

/// The name a save suggests for a name an app chose (TS: the browser's own download naming).
pub fn safe_file_name(name: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    // Composed first, as most file systems and every save dialog show names: a cut then never
    // separates a letter from its accent where one character can hold both.
    let mapped: String = name
        .nfc()
        .filter(|&c| !invisible(c))
        .map(|c| {
            if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') || "/\\:*?\"<>|".contains(c) {
                '-'
            } else {
                c
            }
        })
        .collect();
    // A leading dot hides the file; trailing dots and spaces are dropped by some file systems.
    let trimmed = mapped.trim_matches(|c: char| c.is_whitespace() || c == '.');
    if trimmed.is_empty() {
        return "download".into();
    }
    // Windows reads `com1 .txt` as the device too: trailing spaces and dots leave the stem.
    let stem = trimmed
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ');
    let reserved = matches!(
        stem.to_ascii_uppercase().as_str(),
        "CON" | "PRN" | "AUX" | "NUL"
    ) || ["COM", "LPT"].iter().any(|device| {
        stem.len() == 4
            && stem.is_char_boundary(3)
            && stem[..3].eq_ignore_ascii_case(device)
            && stem.as_bytes()[3].is_ascii_digit()
    });
    let name = if reserved {
        format!("_{trimmed}")
    } else {
        trimmed.to_owned()
    };
    fit(&name)
}

/// Characters that change how a name reads without being seen: bidi controls (which can show an
/// executable's name ending in `.pdf`), zero-width marks and the byte-order mark.
fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{061C}' | '\u{200B}'..='\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2060}'..='\u{2069}' | '\u{FEFF}'
    )
}

/// `name` cut to [`MAX_SAVED_NAME_BYTES`] at a grapheme boundary, keeping a short extension.
fn fit(name: &str) -> String {
    if name.len() <= MAX_SAVED_NAME_BYTES {
        return name.to_owned();
    }
    let extension = name
        .rfind('.')
        .map(|at| &name[at..])
        .filter(|extension| extension.len() <= 16 && extension.len() < name.len());
    let extension = extension.unwrap_or("");
    let stem = &name[..name.len() - extension.len()];
    let room = MAX_SAVED_NAME_BYTES - extension.len();
    // At a grapheme boundary: a letter and the marks drawn on it stay together.
    let end = unicode_segmentation::UnicodeSegmentation::grapheme_indices(stem, true)
        .map(|(at, grapheme)| at + grapheme.len())
        .take_while(|end| *end <= room)
        .last()
        // One grapheme longer than the room (a letter under hundreds of marks) is cut at a
        // character instead, so the name never becomes a bare, hidden extension.
        .unwrap_or_else(|| {
            let mut end = room.min(stem.len());
            while !stem.is_char_boundary(end) {
                end -= 1;
            }
            end
        });
    format!("{}{extension}", &stem[..end])
}

/// TS: `Save ${names} from ${app.server}?`, naming each file as it will be suggested.
pub fn download_prompt(files: &[AppDownload], server: &str) -> String {
    let names = files
        .iter()
        .map(|file| safe_file_name(file.name()))
        .collect::<Vec<_>>()
        .join(", ");
    format!("Save {names} from {}?", super::requests::one_line(server))
}

impl AppDownload {
    /// The name the app gave the file (TS `downloadName`).
    pub fn name(&self) -> &str {
        match self {
            Self::Embedded { name, .. } | Self::Link { name, .. } => name,
        }
    }
}

/// Refuses a request that would ask more than [`MAX_DOWNLOAD_FILES`] times.
pub fn check_download_count(files: &[AppDownload]) -> Result<(), AppFailure> {
    if files.len() > MAX_DOWNLOAD_FILES {
        return Err(AppFailure::Refused(
            "Too many files to save at once.".into(),
        ));
    }
    Ok(())
}

/// The bytes one request has saved so far, against [`MAX_DOWNLOAD_TOTAL_BYTES`].
#[derive(Debug, Default)]
pub struct DownloadTotal(usize);

impl DownloadTotal {
    /// Counts `file`, or refuses it (counting nothing) when it would pass the total.
    pub fn add(&mut self, file: &DownloadBytes) -> Result<(), AppFailure> {
        let next = self.0.saturating_add(file.bytes.len());
        if next > MAX_DOWNLOAD_TOTAL_BYTES {
            return Err(AppFailure::Refused("Too much to save at once.".into()));
        }
        self.0 = next;
        Ok(())
    }
}

/// TS `downloadFile`'s per-file checks: an embedded file's bytes, or the first content of the
/// linked resource the server read (`content`), whose declared type wins.
pub fn download_bytes(
    file: &AppDownload,
    content: Option<&Value>,
) -> Result<DownloadBytes, AppFailure> {
    let name = safe_file_name(file.name());
    let (bytes, mime_type) = match file {
        AppDownload::Embedded {
            mime_type, bytes, ..
        } => (Some(bytes.clone()), mime_type.clone()),
        AppDownload::Link { mime_type, .. } => {
            let declared = content
                .and_then(|content| content.get("mimeType"))
                .and_then(Value::as_str);
            (
                content.and_then(mcp_resource_bytes),
                declared
                    .map(str::to_owned)
                    .or_else(|| mime_type.clone())
                    .unwrap_or_else(|| "application/octet-stream".into()),
            )
        }
    };
    let Some(bytes) = bytes else {
        return Err(AppFailure::Refused(format!("{name} has no contents.")));
    };
    if bytes.len() > MAX_DOWNLOAD_BYTES {
        return Err(AppFailure::Refused(format!("{name} is too large to save.")));
    }
    Ok(DownloadBytes {
        name,
        mime_type,
        bytes,
    })
}

/// Writes `bytes` to `path`, the path the reader picked in the save dialog (which asked before
/// replacing a file there). The bytes go to a new file beside it first, so a failed write leaves
/// any file at `path` as it was; the new file is then renamed over `path`, which replaces a
/// symbolic link there rather than writing through it. Nothing is made executable or opened.
///
/// On Unix the chosen folder is opened once and every step works in it, so swapping that folder
/// (or one above it) for a link during the save cannot move the file elsewhere, and only the
/// file written is renamed: a partial name swapped for another file or a link is refused. Another
/// process of the same user can still delete or replace files in the folder it can write.
#[cfg(not(target_arch = "wasm32"))]
pub fn write_new_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    write_new_file_with(path, bytes, || {})
}

/// A name for the partial file, never derived from the chosen name, which can already be as long
/// as a name may be.
#[cfg(not(target_arch = "wasm32"))]
fn partial_name() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    format!(
        ".t3-save-{}-{}.part",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    )
}

/// How many partial names are tried before the save gives up.
#[cfg(not(target_arch = "wasm32"))]
const PARTIAL_TRIES: usize = 16;

#[cfg(not(target_arch = "wasm32"))]
fn split_target(path: &std::path::Path) -> std::io::Result<(&std::path::Path, &std::ffi::OsStr)> {
    let name = path
        .file_name()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "no file name"))?;
    let folder = path
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    Ok((folder, name))
}

/// [`write_new_file`], running `written` once the bytes are synced and before the rename: where a
/// test stands in for another process racing the save.
#[cfg(unix)]
fn write_new_file_with(
    path: &std::path::Path,
    bytes: &[u8],
    written: impl FnOnce(),
) -> std::io::Result<()> {
    use rustix::fs::{AtFlags, Mode, OFlags};
    use std::io::Write;
    let (folder, name) = split_target(path)?;
    let dir = rustix::fs::open(
        folder,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    let mut written = Some(written);
    for _ in 0..PARTIAL_TRIES {
        let partial = partial_name();
        // CREATE with EXCL fails on any name already there, a link included: never followed.
        let file = match rustix::fs::openat(
            &dir,
            partial.as_str(),
            OFlags::WRONLY | OFlags::CREATE | OFlags::EXCL | OFlags::CLOEXEC,
            Mode::from_raw_mode(0o666),
        ) {
            Ok(file) => file,
            Err(rustix::io::Errno::EXIST) => continue,
            Err(error) => return Err(error.into()),
        };
        let mut file = std::fs::File::from(file);
        let saved = file
            .write_all(bytes)
            .and_then(|()| file.sync_all())
            .and_then(|()| {
                if let Some(written) = written.take() {
                    written();
                }
                let ours = rustix::fs::fstat(&file)?;
                let there = rustix::fs::statat(&dir, partial.as_str(), AtFlags::SYMLINK_NOFOLLOW)?;
                if (ours.st_dev, ours.st_ino) != (there.st_dev, there.st_ino) {
                    return Err(std::io::Error::other("the file being saved was replaced"));
                }
                rustix::fs::renameat(&dir, partial.as_str(), &dir, name)?;
                // The rename itself outlives a crash.
                rustix::fs::fsync(&dir)?;
                Ok(())
            });
        if saved.is_err() {
            let _ = rustix::fs::unlinkat(&dir, partial.as_str(), AtFlags::empty());
        }
        return saved;
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "no free name for the partial file",
    ))
}

/// [`write_new_file`] where the folder cannot be held open (Windows): by path.
#[cfg(not(any(unix, target_arch = "wasm32")))]
fn write_new_file_with(
    path: &std::path::Path,
    bytes: &[u8],
    written: impl FnOnce(),
) -> std::io::Result<()> {
    use std::io::Write;
    let (folder, _) = split_target(path)?;
    let mut written = Some(written);
    for _ in 0..PARTIAL_TRIES {
        let partial = folder.join(partial_name());
        // `create_new` never opens an existing file or follows a link at the partial's name.
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&partial)
        {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        let saved = file
            .write_all(bytes)
            .and_then(|()| file.sync_all())
            .and_then(|()| {
                if let Some(written) = written.take() {
                    written();
                }
                std::fs::rename(&partial, path)
            });
        if saved.is_err() {
            let _ = std::fs::remove_file(&partial);
        }
        return saved;
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "no free name for the partial file",
    ))
}

#[cfg(test)]
#[path = "downloads_tests.rs"]
mod tests;
