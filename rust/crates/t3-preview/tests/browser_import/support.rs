//! Fixture profile trees. Every path lives in a temp directory; no test reads a real browser.
#![allow(dead_code)]
use aes::Aes128;
use async_trait::async_trait;
use cbc::cipher::{BlockEncryptMut, KeyIvInit, block_padding::Pkcs7};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use t3_preview::browser_import::{
    cookies::ImportedCookie,
    decrypt::{KeyFailure, derive_key},
    importer::{AllowAll, BrowserImporter, CookieSink, ImportPolicy, Keyring, SinkFailure, Target},
    sources::{HostPlatform, PathContext},
};

pub struct Home {
    pub dir: tempfile::TempDir,
}

impl Home {
    pub fn new() -> Self {
        Self {
            dir: tempfile::tempdir().expect("temp home"),
        }
    }
    pub fn path(&self) -> PathBuf {
        self.dir.path().join("home")
    }
    pub fn config(&self) -> PathBuf {
        self.path().join(".config")
    }
    pub fn outside(&self) -> PathBuf {
        let path = self.dir.path().join("outside");
        std::fs::create_dir_all(&path).expect("outside");
        path
    }
    pub fn context(&self) -> PathContext {
        std::fs::create_dir_all(self.path()).expect("home");
        let home = self.path().to_string_lossy().into_owned();
        PathContext::from_env(HostPlatform::Linux, move |name| {
            (name == "HOME").then(|| home.clone())
        })
    }
}

/// A fixture database, pinned as the importer pins one it resolved.
pub fn at(path: &Path) -> t3_preview::browser_import::confine::Pinned {
    t3_preview::browser_import::confine::Pinned::at(path).expect("pinned")
}

pub fn mkdir(path: &Path) {
    std::fs::create_dir_all(path).expect("mkdir");
}

pub fn write(path: &Path, text: &str) {
    mkdir(path.parent().expect("parent"));
    std::fs::write(path, text).expect("write");
}

#[derive(Clone)]
pub struct ChromiumRow {
    pub host_key: &'static str,
    pub name: &'static str,
    pub value: &'static str,
    pub encrypted: Vec<u8>,
    pub path: &'static str,
    pub expires_utc: i64,
    pub secure: bool,
    pub http_only: bool,
    pub same_site: i64,
    pub partition: &'static str,
}

impl ChromiumRow {
    pub fn plain(host_key: &'static str, name: &'static str, value: &'static str) -> Self {
        Self {
            host_key,
            name,
            value,
            encrypted: Vec::new(),
            path: "/",
            expires_utc: 0,
            secure: false,
            http_only: false,
            same_site: -1,
            partition: "",
        }
    }
    pub fn encrypted(host_key: &'static str, name: &'static str, encrypted: Vec<u8>) -> Self {
        Self {
            encrypted,
            ..Self::plain(host_key, name, "")
        }
    }
}

pub fn encrypt_cbc(prefix: &str, passphrase: &str, plaintext: &[u8]) -> Vec<u8> {
    let key = derive_key(passphrase.as_bytes());
    let ciphertext = cbc::Encryptor::<Aes128>::new((&key).into(), &[0x20u8; 16].into())
        .encrypt_padded_vec_mut::<Pkcs7>(plaintext);
    [prefix.as_bytes(), &ciphertext].concat()
}

/// `v10` or `v11` ciphertext with the schema-24 host binding when `bound`.
pub fn encrypt_value(
    prefix: &str,
    passphrase: &str,
    host_key: &str,
    value: &str,
    bound: bool,
) -> Vec<u8> {
    let mut plaintext = Vec::new();
    if bound {
        plaintext.extend_from_slice(&Sha256::digest(host_key.as_bytes()));
    }
    plaintext.extend_from_slice(value.as_bytes());
    encrypt_cbc(prefix, passphrase, &plaintext)
}

pub fn create_chromium_database(path: &Path, version: i64, rows: &[ChromiumRow]) {
    mkdir(path.parent().expect("parent"));
    let _ = std::fs::remove_file(path);
    let connection = Connection::open(path).expect("db");
    let partition = if version >= 15 {
        "top_frame_site_key text,"
    } else {
        ""
    };
    connection
        .execute_batch(&format!(
            "create table meta(key text unique not null, value text);
             create table cookies(creation_utc integer, host_key text, {partition}
               name text, value text, encrypted_value blob, path text, expires_utc integer,
               is_secure integer, is_httponly integer, samesite integer);"
        ))
        .expect("schema");
    connection
        .execute(
            "insert into meta values('version', ?1)",
            [version.to_string()],
        )
        .expect("meta");
    for row in rows {
        if version >= 15 {
            connection.execute(
                "insert into cookies(creation_utc, host_key, top_frame_site_key, name, value, encrypted_value, path, expires_utc, is_secure, is_httponly, samesite) values(1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                rusqlite::params![row.host_key, row.partition, row.name, row.value, row.encrypted, row.path, row.expires_utc, row.secure, row.http_only, row.same_site],
            ).expect("row");
        } else {
            connection.execute(
                "insert into cookies(creation_utc, host_key, name, value, encrypted_value, path, expires_utc, is_secure, is_httponly, samesite) values(1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                rusqlite::params![row.host_key, row.name, row.value, row.encrypted, row.path, row.expires_utc, row.secure, row.http_only, row.same_site],
            ).expect("row");
        }
    }
}

pub fn simple_chromium_database(path: &Path, count: usize) {
    let rows: Vec<ChromiumRow> = (0..count)
        .map(|index| {
            let name: &'static str = Box::leak(format!("c{index}").into_boxed_str());
            ChromiumRow::plain("example.com", name, "v")
        })
        .collect();
    create_chromium_database(path, 24, &rows);
}

pub struct FirefoxRow {
    pub host: &'static str,
    pub name: &'static str,
    pub value: &'static str,
    pub expiry: i64,
    pub secure: bool,
    pub same_site: Option<i64>,
    pub raw_same_site: i64,
    pub origin_attributes: &'static str,
}

impl FirefoxRow {
    pub fn new(host: &'static str, name: &'static str, value: &'static str) -> Self {
        Self {
            host,
            name,
            value,
            expiry: 0,
            secure: false,
            same_site: Some(0),
            raw_same_site: 0,
            origin_attributes: "",
        }
    }
}

pub fn create_firefox_database(path: &Path, user_version: i64, rows: &[FirefoxRow]) {
    mkdir(path.parent().expect("parent"));
    let _ = std::fs::remove_file(path);
    let connection = Connection::open(path).expect("db");
    connection
        .execute_batch(
            "create table moz_cookies(id integer primary key, originAttributes text not null default '',
               name text, value text, host text, path text, expiry integer, isSecure integer,
               isHttpOnly integer, sameSite integer, rawSameSite integer);",
        )
        .expect("schema");
    connection
        .execute_batch(&format!("pragma user_version = {user_version}"))
        .expect("version");
    for row in rows {
        connection.execute(
            "insert into moz_cookies(originAttributes, name, value, host, path, expiry, isSecure, isHttpOnly, sameSite, rawSameSite) values(?1, ?2, ?3, ?4, '/', ?5, ?6, 0, ?7, ?8)",
            rusqlite::params![row.origin_attributes, row.name, row.value, row.host, row.expiry, row.secure, row.same_site, row.raw_same_site],
        ).expect("row");
    }
}

/// A Chrome tree: `Local State` naming `profiles`, each with a cookie database.
pub fn chrome_tree(home: &Home, profiles: &[(&str, &str, usize)]) -> PathBuf {
    let root = home.config().join("google-chrome");
    let entries: Vec<String> = profiles
        .iter()
        .map(|(directory, name, _)| format!("\"{directory}\":{{\"name\":\"{name}\"}}"))
        .collect();
    write(
        &root.join("Local State"),
        &format!(
            "{{\"profile\":{{\"info_cache\":{{{}}}}}}}",
            entries.join(",")
        ),
    );
    for (directory, _, count) in profiles {
        simple_chromium_database(&root.join(directory).join("Network/Cookies"), *count);
    }
    root
}

pub fn firefox_tree(home: &Home, profiles: &[(&str, &str, Vec<FirefoxRow>)]) -> PathBuf {
    let root = home.path().join(".mozilla/firefox");
    let mut ini = String::from("[Install4F96D1932A9F858E]\nDefault=Profiles/abc.default\n\n");
    for (index, (directory, name, rows)) in profiles.iter().enumerate() {
        ini.push_str(&format!(
            "[Profile{index}]\nName={name}\nIsRelative=1\nPath={directory}\n\n"
        ));
        create_firefox_database(&root.join(directory).join("cookies.sqlite"), 16, rows);
    }
    write(&root.join("profiles.ini"), &ini);
    root
}

#[derive(Default)]
pub struct SinkLog {
    pub existing: BTreeSet<String>,
    pub written: Vec<(String, ImportedCookie)>,
    pub flushed: Vec<String>,
    pub reject_names: BTreeSet<String>,
    pub existence_checks: usize,
    pub abandoned: Vec<String>,
    /// Claims given back by a dropped import's guard.
    pub released: Vec<String>,
}

#[derive(Clone, Default)]
pub struct FakeSink {
    pub log: Arc<Mutex<SinkLog>>,
    /// The first existence check waits here (later ones do not), so a test can hold one import
    /// open while it starts another.
    pub gate: Option<Arc<tokio::sync::Notify>>,
    pub entered: Option<Arc<tokio::sync::Notify>>,
    pub gated: Arc<std::sync::atomic::AtomicBool>,
}

impl FakeSink {
    pub fn with_existing(ids: &[&str]) -> Self {
        let sink = Self::default();
        sink.log.lock().unwrap().existing = ids.iter().map(|id| (*id).to_owned()).collect();
        sink
    }
    pub fn written(&self) -> Vec<(String, ImportedCookie)> {
        self.log.lock().unwrap().written.clone()
    }
}

#[async_trait]
impl CookieSink for FakeSink {
    /// A new profile is claimed under the lock, as a directory is created; an existing one is
    /// accepted whether or not it was opened before.
    async fn prepare(&self, target: Target<'_>) -> Result<(), SinkFailure> {
        let first = !self.gated.swap(true, std::sync::atomic::Ordering::SeqCst);
        if first && let Some(entered) = &self.entered {
            entered.notify_one();
        }
        if first && let Some(gate) = &self.gate {
            gate.notified().await;
        }
        let mut log = self.log.lock().unwrap();
        log.existence_checks += 1;
        match target {
            Target::New(id) if !log.existing.insert(id.to_owned()) => Err(SinkFailure),
            _ => Ok(()),
        }
    }
    async fn abandon(&self, profile_id: &str) {
        let mut log = self.log.lock().unwrap();
        log.existing.remove(profile_id);
        log.abandoned.push(profile_id.to_owned());
    }
    fn release_unused(&self, profile_id: &str) {
        self.log
            .lock()
            .unwrap()
            .released
            .push(profile_id.to_owned());
    }
    async fn set(&self, profile_id: &str, cookie: &ImportedCookie) -> Result<(), SinkFailure> {
        let mut log = self.log.lock().unwrap();
        if log.reject_names.contains(&cookie.name) {
            return Err(SinkFailure);
        }
        log.written.push((profile_id.to_owned(), cookie.clone()));
        Ok(())
    }
    async fn flush(&self, profile_id: &str) -> Result<(), SinkFailure> {
        self.log.lock().unwrap().flushed.push(profile_id.to_owned());
        Ok(())
    }
}

#[derive(Clone)]
pub struct FakeKeyring {
    pub answer: Result<Option<String>, KeyFailure>,
    pub calls: Arc<Mutex<Vec<String>>>,
}

impl FakeKeyring {
    pub fn none() -> Self {
        Self::answering(Ok(None))
    }
    pub fn answering(answer: Result<Option<String>, KeyFailure>) -> Self {
        Self {
            answer,
            calls: Arc::default(),
        }
    }
    pub fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

impl Keyring for FakeKeyring {
    fn secret(&self, application: &str) -> Result<Option<String>, KeyFailure> {
        self.calls.lock().unwrap().push(application.to_owned());
        self.answer.clone()
    }
}

pub struct Deny(pub &'static str);
impl ImportPolicy for Deny {
    fn check(&self) -> Result<(), String> {
        Err(self.0.to_owned())
    }
}

pub fn importer(home: &Home, sink: &FakeSink, keyring: &FakeKeyring) -> BrowserImporter {
    BrowserImporter::new(
        home.context(),
        Arc::new(sink.clone()),
        Arc::new(keyring.clone()),
        Arc::new(AllowAll),
    )
}

pub fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(path: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entry in std::fs::read_dir(path).expect("dir").flatten() {
            let path = entry.path();
            let metadata = std::fs::symlink_metadata(&path).expect("meta");
            if metadata.is_dir() {
                walk(&path, out);
            } else if metadata.is_file() {
                out.insert(path.clone(), std::fs::read(&path).expect("read"));
            } else {
                out.insert(path.clone(), b"<link>".to_vec());
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(root, &mut out);
    out
}

/// A keyring that runs `hook` while it is asked, as a slow keyring prompt would let the user or
/// another process change files in the meantime.
pub struct HookKeyring(pub Box<dyn Fn() + Send + Sync>);
impl Keyring for HookKeyring {
    fn secret(&self, _application: &str) -> Result<Option<String>, KeyFailure> {
        (self.0)();
        Ok(None)
    }
}

/// A keyring whose first answer waits until the test releases it.
#[derive(Clone)]
pub struct GatedKeyring {
    pub entered: Arc<(Mutex<bool>, std::sync::Condvar)>,
    pub released: Arc<(Mutex<bool>, std::sync::Condvar)>,
    pub finished: Arc<std::sync::atomic::AtomicBool>,
    first: Arc<std::sync::atomic::AtomicBool>,
}
impl GatedKeyring {
    pub fn new() -> Self {
        Self {
            entered: Arc::default(),
            released: Arc::default(),
            finished: Arc::default(),
            first: Arc::new(std::sync::atomic::AtomicBool::new(true)),
        }
    }
    pub fn wait_entered(&self) {
        let (lock, condvar) = &*self.entered;
        let mut entered = lock.lock().unwrap();
        while !*entered {
            entered = condvar.wait(entered).unwrap();
        }
    }
    pub fn release(&self) {
        let (lock, condvar) = &*self.released;
        *lock.lock().unwrap() = true;
        condvar.notify_all();
    }
}
impl Keyring for GatedKeyring {
    fn secret(&self, _application: &str) -> Result<Option<String>, KeyFailure> {
        if self.first.swap(false, std::sync::atomic::Ordering::SeqCst) {
            {
                let (lock, condvar) = &*self.entered;
                *lock.lock().unwrap() = true;
                condvar.notify_all();
            }
            let (lock, condvar) = &*self.released;
            let mut released = lock.lock().unwrap();
            while !*released {
                released = condvar.wait(released).unwrap();
            }
            self.finished
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        Ok(None)
    }
}

pub fn importer_with(
    home: &Home,
    sink: Arc<dyn CookieSink>,
    keyring: Arc<dyn Keyring>,
) -> BrowserImporter {
    BrowserImporter::new(home.context(), sink, keyring, Arc::new(AllowAll))
}
