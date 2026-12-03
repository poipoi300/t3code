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
    let mapped: String = name
        .chars()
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
    let stem = trimmed.split('.').next().unwrap_or_default();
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

/// `name` cut to [`MAX_SAVED_NAME_BYTES`] at a character boundary, keeping a short extension.
fn fit(name: &str) -> String {
    if name.len() <= MAX_SAVED_NAME_BYTES {
        return name.to_owned();
    }
    let extension = name
        .rfind('.')
        .map(|at| &name[at..])
        .filter(|extension| extension.len() <= 16 && extension.len() < name.len());
    let extension = extension.unwrap_or("");
    let mut stem = &name[..name.len() - extension.len()];
    let room = MAX_SAVED_NAME_BYTES - extension.len();
    let mut end = room.min(stem.len());
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    stem = &stem[..end];
    format!("{stem}{extension}")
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
#[cfg(not(target_arch = "wasm32"))]
pub fn write_new_file(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let folder = path
        .parent()
        .filter(|folder| !folder.as_os_str().is_empty())
        .unwrap_or(std::path::Path::new("."));
    if path.file_name().is_none() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "no file name",
        ));
    }
    for _ in 0..16 {
        // Not derived from the chosen name, which can already be as long as a name may be.
        let partial = folder.join(format!(
            ".t3-save-{}-{}.part",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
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
        let written = file
            .write_all(bytes)
            .and_then(|()| file.sync_all())
            .and_then(|()| std::fs::rename(&partial, path));
        if written.is_err() {
            let _ = std::fs::remove_file(&partial);
        }
        return written;
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AlreadyExists,
        "no free name for the partial file",
    ))
}

#[cfg(test)]
#[path = "downloads_tests.rs"]
mod tests;
