//! A guest's multipart message, read once and staged under names the server made.
//!
//! The limits are `UPLOAD_LIMITS` and `readSubmission` in `apps/server/src/guest/http.ts`: at most
//! four files and four more parts, 10 MiB of files and 64 KiB of everything else, and a 16 KiB
//! header block per part. The guest's file names are only ever data: a staged file is named by its
//! position, inside a directory the server just made and nobody else can write.

use std::{io, path::Path};

use axum::http::header::{CONTENT_DISPOSITION, CONTENT_TYPE};
use t3_cloud::guest::GuestFailure;
use t3_contracts::guest_share::{
    GUEST_MESSAGE_MAX_ATTACHMENT_BYTES, GUEST_MESSAGE_MAX_ATTACHMENTS,
};
use t3_host::guest::GuestUpload;
use tokio::io::AsyncWriteExt;

/// Beside the attachments directory, so a staged file is never mistaken for an attachment.
pub(crate) const STAGING_DIRECTORY: &str = "guest-upload-staging";
const PREFIX: &str = "upload-";
/// A directory a crash left behind is removed once it is this old.
const STALE_AFTER: std::time::Duration = std::time::Duration::from_secs(60 * 60);

const MAX_PARTS: usize = GUEST_MESSAGE_MAX_ATTACHMENTS + 4;
const MAX_FILE_BYTES: u64 = GUEST_MESSAGE_MAX_ATTACHMENT_BYTES;
/// The most a message can take on the wire, parts and boundaries included.
///
/// A declared `Content-Length` over this is refused before a byte is read. A body with no length
/// is refused as it streams, when the reader passes this many bytes before the closing
/// `--boundary--` has been read: the closing line's own final CRLF is an epilogue, which the
/// reader never waits for, so a chunked body can end up to two bytes longer than a declared one and
/// still be taken. The difference is the epilogue and never a byte of a part.
pub(crate) const MAX_BODY_BYTES: u64 = GUEST_MESSAGE_MAX_ATTACHMENT_BYTES + 64 * 1024;
/// The header block of one part (`constMaxSize` in the parser's `headers.ts`).
const MAX_HEADER_BYTES: usize = 16 * 1024;

/// Why a body is not a message.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Refused {
    /// A refusal the guest is told by its reason.
    Guest(GuestFailure),
    /// A well-formed request that is not a message: a duplicate or missing field, a text that is
    /// too long.
    Invalid,
}

/// The message a body held. Dropping it removes the staged files.
pub(super) struct Submission {
    pub share: String,
    pub text: String,
    pub uploads: Vec<GuestUpload>,
    _staging: tempfile::TempDir,
}

/// The directory staged uploads live under, removing what a crash left in it.
pub(crate) fn prepare_root(root: &Path) -> io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(root)?;
    for entry in std::fs::read_dir(root)?.flatten() {
        let stale = entry.file_name().to_string_lossy().starts_with(PREFIX)
            && entry
                .metadata()
                .and_then(|metadata| metadata.modified())
                .ok()
                .and_then(|modified| modified.elapsed().ok())
                .is_some_and(|age| age > STALE_AFTER);
        if stale {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    Ok(())
}

impl Refused {
    /// `None` is a request that was not valid (a `400 invalid`); otherwise what the guest is told.
    pub(super) fn into_error(self) -> Option<t3_cloud::Error> {
        match self {
            Self::Guest(reason) => Some(t3_cloud::Error::Guest(reason)),
            Self::Invalid => None,
        }
    }
}

fn refused(error: &multer::Error) -> Refused {
    use multer::Error::{FieldSizeExceeded, StreamSizeExceeded};
    Refused::Guest(match error {
        FieldSizeExceeded { .. } | StreamSizeExceeded { .. } => GuestFailure::TooLarge,
        _ => GuestFailure::Rejected,
    })
}

fn failed(_: io::Error) -> Refused {
    Refused::Guest(GuestFailure::Rejected)
}

/// One header of a part as text: what its bytes say, read as UTF-8 (a browser writes a file name
/// as it is).
///
/// `multer` keeps one value per header name, the last, so a part that repeats `Content-Disposition`
/// or `Content-Type` is read by its last one. The TypeScript parser gets a list and refuses a
/// disposition that is one. The difference lets a guest choose which of two headers counts, which
/// is what the guest could do with one; nothing is checked against the one that lost.
fn header_text(headers: &axum::http::HeaderMap, name: &axum::http::HeaderName) -> Option<String> {
    headers
        .get(name)
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
}

/// A part's headers cannot be longer than the parser of the owner's own server takes.
///
/// The sum is of the headers the map holds: a name repeated in one part keeps its last value, so a
/// part can arrive with more raw header bytes than this counts (at most `multer`'s 32 headers of
/// 16 KiB each, inside the body cap, and none of it is kept or logged).
fn headers_fit(headers: &axum::http::HeaderMap) -> bool {
    headers
        .iter()
        .map(|(name, value)| name.as_str().len() + value.as_bytes().len() + 4)
        .sum::<usize>()
        <= MAX_HEADER_BYTES
}

/// Reads the whole body, staging each `file` part under `root`.
pub(super) async fn read(
    body: axum::body::Body,
    boundary: String,
    root: &Path,
) -> Result<Submission, Refused> {
    let directory = root.to_owned();
    let staging = tokio::task::spawn_blocking(move || {
        prepare_root(&directory)?;
        let mut builder = tempfile::Builder::new();
        builder.prefix(PREFIX);
        // `tempfile` already makes its directories 0700; say so, so no umask or default can widen it.
        #[cfg(unix)]
        builder.permissions(
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700),
        );
        builder.tempdir_in(&directory)
    })
    .await
    .map_err(|error| failed(io::Error::other(error)))?
    .map_err(failed)?;
    let limits = multer::Constraints::new().size_limit(
        multer::SizeLimit::new()
            .whole_stream(MAX_BODY_BYTES)
            .per_field(MAX_FILE_BYTES),
    );
    let mut parts = multer::Multipart::with_constraints(body.into_data_stream(), boundary, limits);
    let (mut share, mut text) = (None::<String>, None::<String>);
    let (mut duplicated, mut seen) = (false, 0);
    let mut uploads = Vec::new();
    while let Some(mut part) = parts.next_field().await.map_err(|error| refused(&error))? {
        seen += 1;
        if seen > MAX_PARTS {
            return Err(Refused::Guest(GuestFailure::TooManyFiles));
        }
        // Name, file name and type are read as the TypeScript server's parser reads them, not as
        // `multer` does: it takes `filename*`, which `multer` does not, and refuses a quoted
        // string that never closes. A part with no usable disposition or no name is a form no
        // browser sends.
        let disposition = match header_text(part.headers(), &CONTENT_DISPOSITION) {
            None => t3_cloud::guest::Disposition {
                kind: String::new(),
                name: None,
                filename: None,
            },
            Some(text) => match t3_cloud::guest::parse_disposition(&text) {
                Some(disposition) => disposition,
                None => return Err(Refused::Guest(GuestFailure::Rejected)),
            },
        };
        let name = match disposition.name {
            Some(name) => name,
            None if disposition.kind == "form-data" => {
                return Err(Refused::Guest(GuestFailure::Rejected));
            }
            None => String::new(),
        };
        if !headers_fit(part.headers()) {
            return Err(Refused::Guest(GuestFailure::Rejected));
        }
        let filename = disposition.filename;
        let content_type = t3_cloud::guest::part_content_type(
            header_text(part.headers(), &CONTENT_TYPE).as_deref(),
            filename.is_some(),
        );
        // A file is a part with a file name, or one that says it is raw bytes, or the part this
        // page names `file`, which is never dropped for want of the other two.
        let is_file =
            filename.is_some() || content_type == "application/octet-stream" || name == "file";
        if is_file {
            // A file under any other name is read as far as the limits and never stored.
            let keep = name == "file";
            let mut staged = None;
            if keep {
                let path = staging.path().join(uploads.len().to_string());
                let mut options = tokio::fs::OpenOptions::new();
                options.write(true).create_new(true);
                #[cfg(unix)]
                options.mode(0o600);
                staged = Some((options.open(&path).await.map_err(failed)?, path));
            }
            while let Some(chunk) = part.chunk().await.map_err(|error| refused(&error))? {
                if let Some((file, _)) = staged.as_mut() {
                    file.write_all(&chunk).await.map_err(failed)?;
                }
            }
            if let Some((mut file, path)) = staged {
                file.flush().await.map_err(failed)?;
                uploads.push(GuestUpload {
                    name: filename.unwrap_or_default(),
                    content_type,
                    path,
                });
            }
            continue;
        }
        let value = part.bytes().await.map_err(|error| refused(&error))?;
        let value = String::from_utf8_lossy(&value).into_owned();
        let slot = match name.as_str() {
            "shareId" => &mut share,
            "text" => &mut text,
            _ => continue,
        };
        duplicated |= slot.replace(value).is_some();
    }
    let (Some(share), false) = (share, duplicated) else {
        return Err(Refused::Invalid);
    };
    Ok(Submission {
        share,
        // Form data sends every line break as CRLF; the textarea gave the guest LF.
        text: text.unwrap_or_default().replace("\r\n", "\n"),
        uploads,
        _staging: staging,
    })
}

/// The boundary a multipart `content-type` names, or none.
pub(super) fn boundary(content_type: &str) -> Option<String> {
    multer::parse_boundary(content_type).ok()
}

/// Whether the request carries multipart form data (`readSubmission`'s test).
pub(super) fn is_multipart(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("multipart/form-data"))
}

pub(super) fn declared_length(headers: &axum::http::HeaderMap) -> Option<u64> {
    headers
        .get(axum::http::header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .trim()
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Each request's directory and file are the server's alone: no group or other bits, so a
    /// process of another user cannot read a guest's bytes while they wait to be stored.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_request_stages_into_a_directory_and_file_only_this_user_can_open() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join("staging");
        let body = "--B\r\nContent-Disposition: form-data; name=\"shareId\"\r\n\r\ns\r\n--B\r\n\
            Content-Disposition: form-data; name=\"file\"; filename=\"a.txt\"\r\n\
            Content-Type: text/plain\r\n\r\nhello\r\n--B--\r\n";
        let submission = read(axum::body::Body::from(body), "B".into(), &staging)
            .await
            .unwrap_or_else(|_| panic!("a readable body"));
        let file = &submission.uploads[0].path;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&staging), 0o700, "the staging root");
        assert_eq!(
            mode(file.parent().unwrap()),
            0o700,
            "this request's directory"
        );
        assert_eq!(mode(file), 0o600, "the staged file");
    }

    #[test]
    fn a_stale_staging_directory_is_removed_and_a_fresh_one_kept() {
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join("staging");
        std::fs::create_dir(&staging).unwrap();
        let stale = staging.join("upload-old");
        let fresh = staging.join("upload-new");
        let other = staging.join("keep-me");
        for dir in [&stale, &fresh, &other] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("0"), b"x").unwrap();
        }
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 60 * 60);
        for dir in [&stale, &other] {
            std::fs::File::open(dir).unwrap().set_modified(old).unwrap();
        }
        prepare_root(&staging).unwrap();
        assert!(!stale.exists(), "a crash's leftover stays forever");
        assert!(fresh.exists(), "a running upload was removed");
        assert!(
            other.exists(),
            "only the server's own directories are removed"
        );
    }
}
