//! Reading a browser's cookie database.
//!
//! Ports `ChromiumCookies.ts`, `FirefoxCookies.ts` and `CookieDatabase.ts`. The source database
//! is never opened by SQLite: its bytes (and write-ahead log) are copied, within a size limit,
//! into a private directory and read there, so the browser's files are never written, locked or
//! replayed, and a corrupt or hostile database can only fail the copy.
use super::{
    confine::{self, Pinned, Refusal},
    decrypt::{KeyFailure, KeyMaterial, decrypt_value},
};
use rusqlite::{Connection, OpenFlags, limits::Limit};
use std::{
    fmt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// Largest cookie database, with its write-ahead log, that is read. A real one is a few
/// megabytes.
pub const MAX_DATABASE_BYTES: u64 = 128 * 1024 * 1024;
/// Most cookie rows read from one database. Chromium itself keeps about 3,300.
pub const MAX_COOKIE_ROWS: usize = 100_000;
/// Largest single column read; a cookie is at most a few kilobytes.
const MAX_COLUMN_BYTES: i32 = 64 * 1024;
/// Bound on SQL program size, so a hostile schema cannot make a statement expensive to compile.
const MAX_VDBE_OPS: i32 = 25_000;
/// Bound on the text of any statement, including the schema SQLite parses.
const MAX_SQL_BYTES: i32 = 64 * 1024;
const READ_DEADLINE: Duration = Duration::from_secs(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SameSite {
    Unspecified,
    NoRestriction,
    Lax,
    Strict,
}

/// A cookie value. It reaches the destination and nowhere else: `Debug` hides it and there is
/// no `Display`.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);
impl Secret {
    pub fn new(value: String) -> Self {
        Self(value)
    }
    pub fn expose(&self) -> &str {
        &self.0
    }
}
impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct ImportedCookie {
    pub url: String,
    pub name: String,
    pub value: Secret,
    /// Left out for host-only cookies; Electron-style stores widen any supplied domain.
    pub domain: Option<String>,
    pub path: String,
    pub secure: bool,
    pub http_only: bool,
    pub expiration_date: Option<i64>,
    pub same_site: SameSite,
}
impl fmt::Debug for ImportedCookie {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImportedCookie")
            .field("value", &self.value)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Default)]
pub struct CookieRead {
    pub cookies: Vec<ImportedCookie>,
    pub undecryptable: usize,
    pub undecryptable_hosts: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadFailure {
    ReadFailed,
    Key(KeyFailure),
}

impl From<Refusal> for ReadFailure {
    fn from(_: Refusal) -> Self {
        Self::ReadFailed
    }
}
impl From<rusqlite::Error> for ReadFailure {
    fn from(_: rusqlite::Error) -> Self {
        Self::ReadFailed
    }
}

pub fn bare_host(host: &str) -> &str {
    host.strip_prefix('.').unwrap_or(host)
}

/// `cookieScope`: the URL a cookie is set for, and its domain when it is a domain cookie.
pub fn cookie_scope(host: &str, path: &str, secure: bool) -> (String, Option<String>) {
    let bare = bare_host(host);
    let authority = if bare.contains(':') && !(bare.starts_with('[') && bare.ends_with(']')) {
        format!("[{bare}]")
    } else {
        bare.to_owned()
    };
    let scheme = if secure { "https" } else { "http" };
    (
        format!("{scheme}://{authority}{path}"),
        host.starts_with('.').then(|| host.to_owned()),
    )
}

/// A private, owner-only copy of a cookie database, deleted on drop.
pub struct Snapshot {
    _directory: tempfile::TempDir,
    path: PathBuf,
}

impl Snapshot {
    /// `database` has been resolved inside a confined root. Its `-wal` sibling, opened from the
    /// same directory, comes along so writes the browser had not yet checkpointed are not lost;
    /// a missing one is fine. Together they stay within [`MAX_DATABASE_BYTES`].
    pub fn copy(database: &Pinned) -> Result<Self, ReadFailure> {
        let directory = tempfile::Builder::new()
            .prefix("t3code-cookie-import-")
            .tempdir()
            .map_err(|_| ReadFailure::ReadFailed)?;
        // Owner-only whatever the umask: the copy holds encrypted cookies.
        std::fs::set_permissions(
            directory.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .map_err(|_| ReadFailure::ReadFailed)?;
        // Both files are opened before either is copied, so their sizes are checked together.
        let main = database.open(MAX_DATABASE_BYTES)?;
        let wal_source = database.sibling("-wal");
        let wal = match wal_source.open(MAX_DATABASE_BYTES) {
            Ok(file) => Some(file),
            Err(Refusal::Missing) => None,
            Err(refusal) => return Err(refusal.into()),
        };
        let main_size = confine::size(&main)?;
        let wal_size = wal.as_ref().map(confine::size).transpose()?.unwrap_or(0);
        if main_size.saturating_add(wal_size) > MAX_DATABASE_BYTES {
            return Err(ReadFailure::ReadFailed);
        }
        let path = directory.path().join(database.name());
        confine::copy_open(main, &path, MAX_DATABASE_BYTES - wal_size)?;
        if let Some(wal) = wal {
            confine::copy_open(
                wal,
                &directory.path().join(wal_source.name()),
                MAX_DATABASE_BYTES - main_size,
            )?;
        }
        Ok(Self {
            _directory: directory,
            path,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn connection(&self) -> Result<Connection, ReadFailure> {
        // The copy is ours, and replaying its WAL needs a writable handle.
        let connection = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        connection.pragma_update(None, "query_only", true)?;
        // Functions named in the schema (views, triggers, defaults) are not run on its say-so.
        connection.pragma_update(None, "trusted_schema", false)?;
        connection.set_limit(Limit::SQLITE_LIMIT_LENGTH, MAX_COLUMN_BYTES)?;
        connection.set_limit(Limit::SQLITE_LIMIT_SQL_LENGTH, MAX_SQL_BYTES)?;
        connection.set_limit(Limit::SQLITE_LIMIT_VDBE_OP, MAX_VDBE_OPS)?;
        let deadline = Instant::now() + READ_DEADLINE;
        connection.progress_handler(1000, Some(move || Instant::now() > deadline))?;
        Ok(connection)
    }
}

/// Only an ordinary table is read: a view named `cookies` could hide an arbitrarily expensive
/// query, a virtual table would load its module, and a generated column computes an expression
/// the file chose for every row. As in the file viewer (`file_formats/sqlite.rs`), a table whose
/// schema text declares it virtual is refused even when its row claims a b-tree.
fn is_table(connection: &Connection, name: &str) -> Result<bool, ReadFailure> {
    let Some((has_btree, sql)) = connection
        .query_row(
            "select rootpage != 0, sql from sqlite_master where type = 'table' and name = ?1",
            [name],
            |row| Ok((row.get::<_, bool>(0)?, row.get::<_, String>(1)?)),
        )
        .map(Some)
        .or_else(|error| match error {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(other),
        })?
    else {
        return Ok(false);
    };
    if !has_btree || declares_virtual(&sql) {
        return Ok(false);
    }
    // `hidden` is 2 or 3 for a generated column (`table_xinfo`).
    let generated: i64 = connection.query_row(
        "select count(*) from pragma_table_xinfo(?1) where hidden in (2, 3)",
        [name],
        |row| row.get(0),
    )?;
    Ok(generated == 0)
}

/// The words of schema text, skipping comments and punctuation (as `file_formats/sqlite.rs`).
fn words(sql: &str) -> impl Iterator<Item = &str> {
    let is_word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    let mut rest = sql;
    std::iter::from_fn(move || {
        loop {
            if let Some(after) = rest.strip_prefix("--") {
                rest = after.split_once('\n').map_or("", |(_, next)| next);
            } else if let Some(after) = rest.strip_prefix("/*") {
                rest = after.split_once("*/").map_or("", |(_, next)| next);
            } else {
                let mut characters = rest.chars();
                let first = characters.next()?;
                if !is_word(first) {
                    rest = characters.as_str();
                    continue;
                }
                let end = rest.find(|c| !is_word(c)).unwrap_or(rest.len());
                let (word, after) = rest.split_at(end);
                rest = after;
                return Some(word);
            }
        }
    })
}

/// Whether SQLite reads this schema text as `CREATE VIRTUAL TABLE`, however it is spaced or
/// commented.
fn declares_virtual(sql: &str) -> bool {
    words(sql)
        .nth(1)
        .is_some_and(|word| word.eq_ignore_ascii_case("virtual"))
}

/// How many cookies a profile holds, as shown in the wizard. Firefox counts default-container
/// cookies only because containers cannot be represented in the destination.
pub fn count_cookies(database: &Pinned, firefox: bool) -> Option<i64> {
    let snapshot = Snapshot::copy(database).ok()?;
    let connection = snapshot.connection().ok()?;
    let (table, sql) = if firefox {
        (
            "moz_cookies",
            "select count(*) from moz_cookies where originAttributes = ''",
        )
    } else {
        ("cookies", "select count(*) from cookies")
    };
    if !is_table(&connection, table).ok()? {
        return None;
    }
    connection.query_row(sql, [], |row| row.get(0)).ok()
}

fn same_site_chromium(value: i64) -> SameSite {
    match value {
        0 => SameSite::NoRestriction,
        1 => SameSite::Lax,
        2 => SameSite::Strict,
        _ => SameSite::Unspecified,
    }
}

const WEBKIT_EPOCH_OFFSET_SECONDS: i64 = 11_644_473_600;

fn webkit_to_unix(seconds: i64) -> Option<i64> {
    (seconds > 0).then(|| seconds - WEBKIT_EPOCH_OFFSET_SECONDS)
}

pub fn read_chromium(database: &Pinned, keys: &KeyMaterial) -> Result<CookieRead, ReadFailure> {
    let snapshot = Snapshot::copy(database)?;
    let connection = snapshot.connection()?;
    if !is_table(&connection, "cookies")? || !is_table(&connection, "meta")? {
        return Err(ReadFailure::ReadFailed);
    }
    let schema_version: i64 = connection
        .query_row(
            "select value from meta where key = 'version' limit 1",
            [],
            |row| {
                let value = row.get_ref(0)?;
                match value {
                    rusqlite::types::ValueRef::Integer(number) => Ok(number),
                    rusqlite::types::ValueRef::Text(text) => std::str::from_utf8(text)
                        .ok()
                        .and_then(|text| text.trim().parse::<i64>().ok())
                        .ok_or(rusqlite::Error::InvalidQuery),
                    _ => Err(rusqlite::Error::InvalidQuery),
                }
            },
        )
        .map_err(|_| ReadFailure::ReadFailed)?;
    if schema_version < 0 {
        return Err(ReadFailure::ReadFailed);
    }
    let partition = if schema_version >= 15 {
        "top_frame_site_key"
    } else {
        "'' as top_frame_site_key"
    };
    let mut statement = connection.prepare(&format!(
        "select host_key, name, value, encrypted_value, path, expires_utc / 1000000, \
         is_secure, is_httponly, samesite, {partition} from cookies limit {}",
        MAX_COOKIE_ROWS + 1
    ))?;
    let mut rows = statement.query([])?;
    let mut read = CookieRead::default();
    let mut seen = 0usize;
    let mut saw_v11 = false;
    while let Some(row) = rows.next()? {
        seen += 1;
        if seen > MAX_COOKIE_ROWS {
            return Err(ReadFailure::ReadFailed);
        }
        let host_key: String = row.get(0)?;
        let name: String = row.get(1)?;
        let plain: String = row.get(2)?;
        let encrypted: Vec<u8> = row.get(3)?;
        let path: String = row.get(4)?;
        let expires: i64 = row.get(5)?;
        let secure = row.get::<_, i64>(6)? == 1;
        let http_only = row.get::<_, i64>(7)? == 1;
        let same_site = same_site_chromium(row.get(8)?);
        let partition_key: String = row.get(9)?;
        let skip = |read: &mut CookieRead| {
            read.undecryptable += 1;
            let host = bare_host(&host_key).to_owned();
            if !read.undecryptable_hosts.contains(&host) {
                read.undecryptable_hosts.push(host);
            }
        };
        // Partitioned cookies cannot be represented in the destination.
        if !partition_key.is_empty() {
            skip(&mut read);
            continue;
        }
        saw_v11 |= encrypted.starts_with(b"v11");
        let value = if encrypted.is_empty() {
            Some(plain)
        } else {
            decrypt_value(&encrypted, keys, &host_key, schema_version)
        };
        let Some(value) = value else {
            skip(&mut read);
            continue;
        };
        let (url, domain) = cookie_scope(&host_key, &path, secure);
        read.cookies.push(ImportedCookie {
            url,
            name,
            value: Secret::new(value),
            domain,
            path,
            secure,
            http_only,
            expiration_date: webkit_to_unix(expires),
            same_site,
        });
    }
    // Nothing could be read and the keyring is why: report that, not an empty import.
    if read.cookies.is_empty()
        && saw_v11
        && let Some(failure) = keys.cbc_v11_failure
    {
        return Err(ReadFailure::Key(failure));
    }
    Ok(read)
}

fn same_site_firefox(value: Option<i64>, raw: Option<i64>) -> SameSite {
    match (value, raw) {
        (None, _) => SameSite::Unspecified,
        (Some(1), Some(0)) => SameSite::Unspecified,
        (Some(0), _) => SameSite::NoRestriction,
        (Some(1), _) => SameSite::Lax,
        (Some(2), _) => SameSite::Strict,
        _ => SameSite::Unspecified,
    }
}

pub fn read_firefox(database: &Pinned) -> Result<CookieRead, ReadFailure> {
    let snapshot = Snapshot::copy(database)?;
    let connection = snapshot.connection()?;
    if !is_table(&connection, "moz_cookies")? {
        return Err(ReadFailure::ReadFailed);
    }
    let schema_version: i64 = connection.query_row("pragma user_version", [], |row| row.get(0))?;
    // Schemas 10-14 defaulted sameSite to Lax; rawSameSite keeps the declared value.
    let raw = if (10..=14).contains(&schema_version) {
        "rawSameSite"
    } else {
        "null as rawSameSite"
    };
    // Containers and private windows cannot be represented, and importing them would collapse
    // distinct sessions.
    let mut statement = connection.prepare(&format!(
        "select host, name, value, path, expiry, isSecure, isHttpOnly, sameSite, {raw} \
         from moz_cookies where originAttributes = '' limit {}",
        MAX_COOKIE_ROWS + 1
    ))?;
    let mut rows = statement.query([])?;
    let mut read = CookieRead::default();
    let mut seen = 0usize;
    while let Some(row) = rows.next()? {
        seen += 1;
        if seen > MAX_COOKIE_ROWS {
            return Err(ReadFailure::ReadFailed);
        }
        let host: String = row.get(0)?;
        let name: String = row.get(1)?;
        let value: String = row.get(2)?;
        let path: String = row.get(3)?;
        let expiry: i64 = row.get(4)?;
        let secure = row.get::<_, i64>(5)? == 1;
        let http_only = row.get::<_, i64>(6)? == 1;
        let same_site = same_site_firefox(row.get(7)?, row.get(8)?);
        let (url, domain) = cookie_scope(&host, &path, secure);
        // Schema 16+ stores milliseconds; older schemas seconds.
        let expiration_date = if expiry <= 0 {
            None
        } else if schema_version >= 16 {
            Some(expiry / 1000)
        } else {
            Some(expiry)
        };
        read.cookies.push(ImportedCookie {
            url,
            name,
            value: Secret::new(value),
            domain,
            path,
            secure,
            http_only,
            expiration_date,
            same_site,
        });
    }
    Ok(read)
}
