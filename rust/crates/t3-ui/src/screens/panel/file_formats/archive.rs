use std::{
    collections::BTreeMap,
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
    pub entries: BTreeMap<String, Entry>,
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
                BTreeMap::from([(
                    path.to_owned(),
                    Entry::File {
                        data: decoded,
                        range,
                    },
                )])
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

fn zip_entries(bytes: &[u8], limit: usize) -> Result<BTreeMap<String, Entry>, ArchiveError> {
    check_zip_directory(bytes)?;
    let mut archive = ZipArchive::new(Cursor::new(bytes)).map_err(|_| ArchiveError::Damaged)?;
    if archive.len() > MAX_ENTRIES {
        return Err(ArchiveError::EntryLimit);
    }
    let mut entries = BTreeMap::new();
    let mut remaining = limit;
    for index in 0..archive.len() {
        let file = archive.by_index(index).map_err(|_| ArchiveError::Damaged)?;
        let name = file.name().map_err(|_| ArchiveError::Damaged)?;
        let path = normalized_path(&name)?;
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
        entries.insert(path, entry);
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

fn tar_entries(bytes: Arc<Vec<u8>>) -> Result<BTreeMap<String, Entry>, ArchiveError> {
    let mut archive = tar::Archive::new(bytes.as_slice());
    let entries = archive.entries().map_err(|_| ArchiveError::Damaged)?;
    let mut output = BTreeMap::new();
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
        let path = normalized_path(&String::from_utf8_lossy(&raw_path))?;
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
        output.insert(path, contents);
    }
    Ok(output)
}

fn normalized_path(path: &str) -> Result<String, ArchiveError> {
    if path.encode_utf16().take(MAX_PATH + 1).count() > MAX_PATH {
        return Err(ArchiveError::PathLimit);
    }
    let mut parts = Vec::new();
    for part in path
        .split(['/', '\\'])
        .filter(|part| !matches!(*part, "" | "."))
    {
        if part == ".." {
            parts.pop();
        } else {
            parts.push(part);
        }
    }
    Ok(parts.join("/"))
}
