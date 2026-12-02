//! Why files cannot go with one message, as the guest page tells the guest before it uploads
//! (`guestFilesProblem` in `guestStream.logic.ts`). The server checks the same limits again.

use t3_contracts::{
    chat_attachment::PROVIDER_SEND_TURN_SUPPORTED_IMAGE_MIME_TYPES,
    guest_share::{GUEST_MESSAGE_MAX_ATTACHMENT_BYTES, GUEST_MESSAGE_MAX_ATTACHMENTS},
};

/// More files than a message takes.
pub const TOO_MANY: &str = "Attach up to 4 files to a message.";
/// Files past the size a message takes together.
pub const TOO_LARGE: &str = "Attached files can total up to 10 MB per message.";
/// An empty file, or an image the owner's composer does not take.
pub const UNSUPPORTED: &str =
    "This file cannot be attached. Images must be PNG, JPEG, GIF, or WebP.";

/// The first reason these files (each a type and a size) cannot be attached, or none: at most four
/// files, 10 MB in all, none empty, and images only in the types the owner's composer takes.
pub fn files_problem<'a>(files: impl IntoIterator<Item = (&'a str, u64)>) -> Option<String> {
    let files: Vec<_> = files.into_iter().collect();
    if files.len() > GUEST_MESSAGE_MAX_ATTACHMENTS {
        return Some(TOO_MANY.to_owned());
    }
    let total = files
        .iter()
        .fold(0_u64, |total, (_, size)| total.saturating_add(*size));
    if total > GUEST_MESSAGE_MAX_ATTACHMENT_BYTES {
        return Some(TOO_LARGE.to_owned());
    }
    let unsupported = files.iter().any(|(kind, size)| {
        let kind = kind.to_lowercase();
        *size == 0
            || (kind.starts_with("image/")
                && !PROVIDER_SEND_TURN_SUPPORTED_IMAGE_MIME_TYPES.contains(&kind.as_str()))
    });
    unsupported.then(|| UNSUPPORTED.to_owned())
}
