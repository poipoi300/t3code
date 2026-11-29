use std::{
    io::{Cursor, Read},
    ops::Range,
    sync::Arc,
};

use flate2::read::MultiGzDecoder;
use zip::ZipArchive;

use super::binary::MAX_BYTES;

const MAX_ENTRIES: usize = 2_048;
const MAX_RATIO: usize = 200;
const MAX_PATH: usize = 1_024;
const MAX_XML_BYTES: usize = 8 * 1024 * 1024;
pub(super) const MAX_ENTRY_BYTES: usize = 10 * 1024 * 1024;
const UNNAMED: &str = "(unnamed)";

#[derive(Debug, thiserror::Error)]
pub(super) enum ArchiveError {
    #[error("The archive is damaged or unsupported.")]
    Damaged,
    #[error("This archive contains more than 2,048 entries.")]
    EntryLimit,
    #[error("The expanded archive exceeds the preview size or compression ratio limit.")]
    SizeLimit,
    #[error("An archive path is too long to preview.")]
    PathLimit,
    #[error("This archive has no readable entries.")]
    Empty,
}

pub(super) struct Archive {
    /// In archive order. Entries that share a name stay separate, as in TS's TAR listing.
    pub entries: Vec<Item>,
}

pub(super) struct Item {
    /// The name as the archive stores it, so a traversal name is shown as it is.
    pub path: String,
    /// A name an extractor could write outside its folder: `..`, absolute or a drive.
    pub unsafe_path: bool,
    pub entry: Entry,
}

impl Item {
    fn new(path: String, entry: Entry) -> Self {
        let path = if path.is_empty() {
            UNNAMED.to_owned()
        } else {
            path
        };
        Self {
            unsafe_path: is_unsafe(&path),
            path,
            entry,
        }
    }
}

pub(super) enum Entry {
    Directory,
    File {
        data: Arc<Vec<u8>>,
        range: Range<usize>,
    },
}

impl Entry {
    pub(super) fn size(&self) -> usize {
        self.bytes().map_or(0, <[u8]>::len)
    }

    pub(super) fn bytes(&self) -> Option<&[u8]> {
        match self {
            Self::Directory => None,
            Self::File { data, range } => data.get(range.clone()),
        }
    }
}

impl Archive {
    pub(super) fn open(name: &str, bytes: Arc<Vec<u8>>) -> Result<Self, ArchiveError> {
        let lower = name.to_ascii_lowercase();
        let expanded_max = MAX_BYTES.min(bytes.len().saturating_mul(MAX_RATIO));
        let entries = if lower.ends_with(".zip")
            || lower.ends_with(".jar")
            || bytes.starts_with(b"PK\x03\x04")
            || bytes.starts_with(b"PK\x05\x06")
        {
            zip_entries(&bytes, expanded_max)?
        } else if lower.ends_with(".gz")
            || lower.ends_with(".tgz")
            || bytes.starts_with(b"\x1f\x8b")
        {
            let decoded = Arc::new(read_at_most(
                MultiGzDecoder::new(bytes.as_slice()),
                expanded_max,
            )?);
            if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
                tar_entries(decoded)?
            } else {
                let file = name.rsplit(['/', '\\']).next().unwrap_or(name);
                let path = if lower.ends_with(".gz") {
                    &file[..file.len() - 3]
                } else {
                    file
                };
                let path = if path.is_empty() { "contents" } else { path };
                let range = 0..decoded.len();
                vec![Item::new(
                    path.to_owned(),
                    Entry::File {
                        data: decoded,
                        range,
                    },
                )]
            }
        } else {
            tar_entries(bytes)?
        };
        if entries.is_empty() {
            return Err(ArchiveError::Empty);
        }
        Ok(Self { entries })
    }
}

fn read_at_most(source: impl Read, limit: usize) -> Result<Vec<u8>, ArchiveError> {
    let mut bytes = Vec::new();
    source
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| ArchiveError::Damaged)?;
    if bytes.len() > limit {
        return Err(ArchiveError::SizeLimit);
    }
    Ok(bytes)
}

fn zip_entries(bytes: &[u8], limit: usize) -> Result<Vec<Item>, ArchiveError> {
    check_zip_directory(bytes)?;
    let mut archive = ZipArchive::new(Cursor::new(bytes)).map_err(|_| ArchiveError::Damaged)?;
    if archive.len() > MAX_ENTRIES {
        return Err(ArchiveError::EntryLimit);
    }
    let mut entries = Vec::new();
    let mut remaining = limit;
    for index in 0..archive.len() {
        let file = archive.by_index(index).map_err(|_| ArchiveError::Damaged)?;
        let name = file.name().map_err(|_| ArchiveError::Damaged)?;
        let path = stored_path(&name)?;
        let directory = file.is_dir();
        let entry_max = if path.ends_with(".xml") {
            remaining.min(MAX_XML_BYTES)
        } else {
            remaining
        };
        if file.size() > entry_max as u64 {
            return Err(ArchiveError::SizeLimit);
        }
        let declared = file.size();
        let data = read_at_most(file, entry_max)?;
        if data.len() as u64 != declared {
            return Err(ArchiveError::Damaged);
        }
        remaining -= data.len();
        let range = 0..data.len();
        let entry = if directory {
            Entry::Directory
        } else {
            Entry::File {
                data: Arc::new(data),
                range,
            }
        };
        entries.push(Item::new(path, entry));
    }
    Ok(entries)
}

fn check_zip_directory(bytes: &[u8]) -> Result<(), ArchiveError> {
    fn u16_at(bytes: &[u8], at: usize) -> Option<usize> {
        Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?) as usize)
    }

    fn u64_at(bytes: &[u8], at: usize) -> Option<usize> {
        usize::try_from(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?)).ok()
    }

    // Inspect the directory envelope before the ZIP reader allocates entry metadata.
    let tail = &bytes[bytes.len().saturating_sub(65_557)..];
    let end = tail
        .windows(4)
        .rposition(|magic| magic == b"PK\x05\x06")
        .ok_or(ArchiveError::Damaged)?;
    let envelope = &tail[end..];
    let count = u16_at(envelope, 10).ok_or(ArchiveError::Damaged)?;
    let comment = u16_at(envelope, 20).ok_or(ArchiveError::Damaged)?;
    if envelope.len() != 22 + comment {
        return Err(ArchiveError::Damaged);
    }

    let end = bytes.len() - envelope.len();
    let (directory_end, size, count) = if let Some(locator) = end
        .checked_sub(20)
        .filter(|locator| bytes[*locator..].starts_with(b"PK\x06\x07"))
    {
        let record = locator.checked_sub(56).ok_or(ArchiveError::Damaged)?;
        let header = &bytes[record..locator];
        if !header.starts_with(b"PK\x06\x06")
            || u64_at(header, 4) != Some(44)
            || u64_at(bytes, locator + 8) != Some(record)
        {
            return Err(ArchiveError::Damaged);
        }
        (
            record,
            u64_at(header, 40).ok_or(ArchiveError::Damaged)?,
            u64_at(header, 32).ok_or(ArchiveError::Damaged)?,
        )
    } else {
        let size = u32::from_le_bytes(
            envelope[12..16]
                .try_into()
                .map_err(|_| ArchiveError::Damaged)?,
        ) as usize;
        (end, size, count)
    };
    if count > MAX_ENTRIES {
        return Err(ArchiveError::EntryLimit);
    }
    let start = directory_end
        .checked_sub(size)
        .ok_or(ArchiveError::Damaged)?;
    let mut directory = &bytes[start..directory_end];
    let mut entries = 0;
    while !directory.is_empty() {
        if directory.len() < 46 || !directory.starts_with(b"PK\x01\x02") {
            return Err(ArchiveError::Damaged);
        }
        entries += 1;
        if entries > MAX_ENTRIES {
            return Err(ArchiveError::EntryLimit);
        }
        let [name, extra, comment] = [28, 30, 32].map(|at| u16_at(directory, at).unwrap_or(0));
        if name > MAX_PATH {
            return Err(ArchiveError::PathLimit);
        }
        directory = directory
            .get(46 + name + extra + comment..)
            .ok_or(ArchiveError::Damaged)?;
    }
    if entries != count {
        return Err(ArchiveError::Damaged);
    }
    Ok(())
}

fn tar_entries(bytes: Arc<Vec<u8>>) -> Result<Vec<Item>, ArchiveError> {
    let mut archive = tar::Archive::new(bytes.as_slice());
    let entries = archive.entries().map_err(|_| ArchiveError::Damaged)?;
    let mut output = Vec::new();
    for (index, entry) in entries.enumerate() {
        if index >= MAX_ENTRIES {
            return Err(ArchiveError::EntryLimit);
        }
        let entry = entry.map_err(|_| ArchiveError::Damaged)?;
        let kind = entry.header().entry_type();
        if !kind.is_dir() && !kind.is_file() {
            continue;
        }
        let raw_path = entry.path_bytes();
        let path = stored_path(&String::from_utf8_lossy(&raw_path))?;
        if path.is_empty() && kind.is_dir() {
            continue;
        }
        let contents = if kind.is_dir() {
            Entry::Directory
        } else {
            let start =
                usize::try_from(entry.raw_file_position()).map_err(|_| ArchiveError::Damaged)?;
            let len = usize::try_from(entry.size()).map_err(|_| ArchiveError::Damaged)?;
            let end = start
                .checked_add(len)
                .filter(|end| *end <= bytes.len())
                .ok_or(ArchiveError::Damaged)?;
            Entry::File {
                data: bytes.clone(),
                range: start..end,
            }
        };
        output.push(Item::new(path, contents));
    }
    Ok(output)
}

/// The stored name, without the `./` that `tar` puts in front of everything.
fn stored_path(path: &str) -> Result<String, ArchiveError> {
    if path.encode_utf16().take(MAX_PATH + 1).count() > MAX_PATH {
        return Err(ArchiveError::PathLimit);
    }
    let mut path = path;
    while let Some(rest) = path.strip_prefix("./") {
        path = rest;
    }
    Ok(if path == "." { "" } else { path }.to_owned())
}

fn is_unsafe(path: &str) -> bool {
    path.starts_with(['/', '\\'])
        || path.split(['/', '\\']).any(|part| part == "..")
        || matches!(path.as_bytes(), [drive, b':', ..] if drive.is_ascii_alphabetic())
}

#[cfg(test)]
pub(super) mod fixtures {
    use std::io::{Cursor, Write};

    use zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};

    /// One TAR member. `kind` is the type flag: `b'0'` file, `b'5'` directory.
    pub fn tar(members: &[(&str, u8, &[u8])]) -> Vec<u8> {
        fn block(name: &[u8], kind: u8, size: usize) -> Vec<u8> {
            let mut header = vec![0_u8; 512];
            header[..name.len().min(100)].copy_from_slice(&name[..name.len().min(100)]);
            header[100..107].copy_from_slice(b"0000644");
            header[124..135].copy_from_slice(format!("{size:011o}").as_bytes());
            header[136..147].copy_from_slice(b"00000000000");
            header[156] = kind;
            header[257..265].copy_from_slice(b"ustar\x0000");
            header[148..156].fill(b' ');
            let sum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
            header[148..155].copy_from_slice(format!("{sum:07o}").as_bytes());
            header[155] = 0;
            header
        }
        let mut out = Vec::new();
        let mut member = |name: &[u8], kind: u8, body: &[u8]| {
            out.extend(block(name, kind, body.len()));
            out.extend(body);
            out.resize(out.len().next_multiple_of(512), 0);
        };
        for (name, kind, body) in members {
            if name.len() > 100 {
                let long = [name.as_bytes(), b"\0"].concat();
                member(b"././@LongLink", b'L', &long);
            }
            member(name.as_bytes(), *kind, body);
        }
        out.extend([0; 1024]);
        out
    }

    pub fn zip(members: &[(&str, &[u8])], method: CompressionMethod) -> Vec<u8> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        for (name, body) in members {
            writer
                .start_file(
                    *name,
                    SimpleFileOptions::default().compression_method(method),
                )
                .expect("member");
            writer.write_all(body).expect("body");
        }
        writer.finish().expect("zip").into_inner()
    }

    pub fn gzip(bytes: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(bytes).expect("gzip");
        encoder.finish().expect("gzip")
    }
}

#[cfg(test)]
mod tests {
    use zip::CompressionMethod::{Deflated, Stored};

    use super::{fixtures::*, *};

    fn open(name: &str, bytes: Vec<u8>) -> Result<Archive, ArchiveError> {
        Archive::open(name, Arc::new(bytes))
    }

    fn paths(archive: &Archive) -> Vec<(&str, bool)> {
        archive
            .entries
            .iter()
            .map(|item| (item.path.as_str(), item.unsafe_path))
            .collect()
    }

    #[test]
    fn an_archive_lists_at_most_2048_entries() {
        let names = (0..=MAX_ENTRIES)
            .map(|index| format!("f{index}"))
            .collect::<Vec<_>>();
        let members = |count: usize| {
            names[..count]
                .iter()
                .map(|name| (name.as_str(), b'0', &b"x"[..]))
                .collect::<Vec<_>>()
        };
        let zipped = |count: usize| {
            names[..count]
                .iter()
                .map(|name| (name.as_str(), &b"x"[..]))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            open("a.tar", tar(&members(MAX_ENTRIES)))
                .expect("2,048")
                .entries
                .len(),
            MAX_ENTRIES
        );
        assert!(matches!(
            open("a.tar", tar(&members(MAX_ENTRIES + 1))),
            Err(ArchiveError::EntryLimit)
        ));
        assert_eq!(
            open("a.zip", zip(&zipped(MAX_ENTRIES), Stored))
                .expect("2,048")
                .entries
                .len(),
            MAX_ENTRIES
        );
        assert!(matches!(
            open("a.zip", zip(&zipped(MAX_ENTRIES + 1), Stored)),
            Err(ArchiveError::EntryLimit)
        ));
    }

    #[test]
    fn an_archive_that_expands_past_the_ratio_is_refused() {
        let zeros = vec![0_u8; 200_000];
        assert!(matches!(
            open("zeros.gz", gzip(&zeros)),
            Err(ArchiveError::SizeLimit)
        ));
        assert!(matches!(
            open("zeros.zip", zip(&[("zeros", &zeros)], Deflated)),
            Err(ArchiveError::SizeLimit)
        ));
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let noise = (0..20_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state as u8
            })
            .collect::<Vec<_>>();
        assert_eq!(
            open("noise.gz", gzip(&noise))
                .expect("incompressible data is fine")
                .entries
                .len(),
            1
        );
    }

    #[test]
    fn a_path_may_be_1024_units_long_and_no_longer() {
        let name = |length: usize| "x".repeat(length);
        let (fits, long) = (name(MAX_PATH), name(MAX_PATH + 1));
        assert_eq!(fits.len(), MAX_PATH);
        assert_eq!(long.len(), MAX_PATH + 1);
        assert!(open("a.tar", tar(&[(&fits, b'0', b"x")])).is_ok());
        assert!(matches!(
            open("a.tar", tar(&[(&long, b'0', b"x")])),
            Err(ArchiveError::PathLimit)
        ));
        assert!(open("a.zip", zip(&[(&fits, b"x")], Stored)).is_ok());
        assert!(matches!(
            open("a.zip", zip(&[(&long, b"x")], Stored)),
            Err(ArchiveError::PathLimit)
        ));
    }

    #[test]
    fn traversal_names_are_shown_as_stored_and_marked() {
        let archive = open(
            "a.tar",
            tar(&[
                ("../../etc/passwd", b'0', b"root"),
                ("/abs/file", b'0', b"abs"),
                ("C:\\win\\evil.txt", b'0', b"win"),
                ("a/../../b", b'0', b"b"),
                ("a/..\\b", b'0', b"b"),
                ("./c", b'0', b"c"),
                ("d/e.txt", b'0', b"e"),
                ("..", b'5', b""),
                ("..", b'0', b"dots"),
            ]),
        )
        .expect("archive");
        assert_eq!(
            paths(&archive),
            [
                ("../../etc/passwd", true),
                ("/abs/file", true),
                ("C:\\win\\evil.txt", true),
                ("a/../../b", true),
                ("a/..\\b", true),
                ("c", false),
                ("d/e.txt", false),
                ("..", true),
                ("..", true),
            ]
        );
        let zipped = open(
            "a.zip",
            zip(
                &[
                    ("../../etc/passwd", b"root"),
                    ("a/../../b", b"b"),
                    ("ok/file", b"ok"),
                ],
                Stored,
            ),
        )
        .expect("zip");
        assert_eq!(
            paths(&zipped),
            [
                ("../../etc/passwd", true),
                ("a/../../b", true),
                ("ok/file", false)
            ]
        );
    }

    #[test]
    fn entries_that_share_a_name_stay_distinct() {
        let archive = open(
            "a.tar",
            tar(&[
                ("dup", b'0', b"first"),
                ("other", b'0', b"o"),
                ("dup", b'0', b"second"),
            ]),
        )
        .expect("archive");
        let contents = archive
            .entries
            .iter()
            .map(|item| (item.path.as_str(), item.entry.bytes().expect("file")))
            .collect::<Vec<_>>();
        assert_eq!(
            contents,
            [
                ("dup", &b"first"[..]),
                ("other", &b"o"[..]),
                ("dup", &b"second"[..])
            ]
        );
    }
}
