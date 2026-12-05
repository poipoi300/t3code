//! A file the reader saves (an app's download, a chat image or video). The native save dialog is
//! the only thing that names the path; the caller only suggests a file name. The bytes are written
//! on a blocking worker, never the UI thread, through a new partial file that is synced, checked
//! and renamed into place (`t3_client::mcp_apps::downloads::write_new_file`).

/// How a save ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SaveOutcome {
    Saved,
    /// The reader closed the dialog.
    Declined,
    /// The dialog could not be shown; nothing was written.
    Unasked(String),
    /// The write failed; the partial file is gone.
    Failed(String),
}

/// Whether this platform saves files: where it has a save dialog and a file system (TS hands web
/// and mobile downloads to the browser or the share sheet, which NSH does not have).
pub fn saves_supported() -> bool {
    cfg!(not(any(
        target_arch = "wasm32",
        target_os = "android",
        target_os = "ios"
    )))
}

/// Asks where to save `bytes`, suggesting `suggested` (already a safe name: see
/// `t3_client::mcp_apps::downloads::safe_file_name`), and writes them there with `write` on a
/// blocking worker.
#[cfg(not(any(target_arch = "wasm32", target_os = "android", target_os = "ios")))]
pub async fn save_bytes(
    suggested: String,
    bytes: Vec<u8>,
    write: impl FnOnce(&std::path::Path, &[u8]) -> std::io::Result<()> + Send + 'static,
) -> SaveOutcome {
    let dialog = nsh_core::file_dialog::SaveDialog::new().file_name(suggested);
    let path = match nsh_core::element::pick_save_path(dialog).await {
        Ok(Some(path)) => path,
        Ok(None) => return SaveOutcome::Declined,
        Err(error) => return SaveOutcome::Unasked(error),
    };
    match nsh_core::prelude::blocking(move || write(&path, &bytes)).await {
        Ok(Ok(())) => SaveOutcome::Saved,
        Ok(Err(error)) => SaveOutcome::Failed(error.to_string()),
        Err(_) => SaveOutcome::Failed("The save did not finish.".to_owned()),
    }
}

/// Where nothing is saved: refused without asking.
#[cfg(any(target_arch = "wasm32", target_os = "android", target_os = "ios"))]
pub async fn save_bytes(
    _suggested: String,
    _bytes: Vec<u8>,
    _write: impl FnOnce(&std::path::Path, &[u8]) -> std::io::Result<()> + 'static,
) -> SaveOutcome {
    SaveOutcome::Unasked("Saving files is unavailable here.".to_owned())
}
