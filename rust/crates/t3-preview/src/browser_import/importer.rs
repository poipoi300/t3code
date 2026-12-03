//! The import itself: confirm the source, read its cookies, write them to an isolated profile.
//!
//! Ports `BrowserImport.make` (`importCookies`, `listSources`, `writeCookies`).
use super::{
    confine::Pinned,
    cookies::{CookieRead, ImportedCookie, ReadFailure, read_chromium, read_firefox},
    decrypt::{KeyFailure, KeyMaterial},
    discovery::{list_source_profiles, open_roots, resolve_cookie_database, unavailable_reason},
    sources::{Engine, PathContext, SOURCES, definition},
};
use async_trait::async_trait;
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};
use t3_contracts::{
    base_schemas::TrimmedNonEmptyString,
    browser_import::{
        BrowserImportFailureReason as Reason, BrowserImportInput, BrowserImportResult,
        BrowserImportSource, BrowserImportSourceId, BrowserImportSourceProfile,
    },
    browser_profile::INCOGNITO_BROWSER_PROFILE_ID,
};

/// Domains listed in a result. The wizard shows three and a count.
pub const MAX_SKIPPED_DOMAINS: usize = 20;

/// Where imported cookies land: one profile of the preview browser, isolated from every other
/// profile and from the browser they came from.
#[async_trait]
pub trait CookieSink: Send + Sync {
    /// Readies the destination before any secret is read. A new profile is claimed at once, so
    /// another writer cannot create it in the meantime, and one that is already there is
    /// refused. An existing profile need not have been opened yet (`resolvePartitionScope` maps
    /// any saved profile, "default" among them, to its partition whether or not it ever ran).
    async fn prepare(&self, target: Target<'_>) -> Result<(), SinkFailure>;
    /// Gives back a new profile [`CookieSink::prepare`] claimed, when the import failed or wrote
    /// no cookie to it (the wizard saves a new profile only when cookies were imported), with
    /// whatever the sink's own writes left in it.
    async fn abandon(&self, _profile_id: &str) {}
    /// Gives back a claimed new profile that is still empty, without waiting: the import was
    /// dropped before it settled.
    fn release_unused(&self, _profile_id: &str) {}
    /// Opens the destination for writing. Called once, before the first write, when there is a
    /// cookie to write. Failing here is the destination being unavailable (TS `getSession`),
    /// not a cookie it refused.
    async fn open(&self, _profile_id: &str) -> Result<(), SinkFailure> {
        Ok(())
    }
    async fn set(&self, profile_id: &str, cookie: &ImportedCookie) -> Result<(), SinkFailure>;
    /// Makes written cookies durable. Called once, after the last write, when any was written.
    async fn flush(&self, profile_id: &str) -> Result<(), SinkFailure>;
    /// Releases whatever the writes held open. Called after every import that wrote or tried to.
    async fn finish(&self, _profile_id: &str) {}
}

/// A destination refusal. It carries no text: a cookie's own contents must not leak through it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SinkFailure;

/// The libsecret lookup for Chromium's Linux cookie key.
pub trait Keyring: Send + Sync {
    /// `Ok(None)` is no keyring at all; the fallback key still unlocks `v10`.
    fn secret(&self, application: &str) -> Result<Option<String>, KeyFailure>;
}

/// The administrator's `browserCookieImport` limit.
pub trait ImportPolicy: Send + Sync {
    /// `Err` is the sentence to show the user.
    fn check(&self) -> Result<(), String>;
}

pub struct AllowAll;
impl ImportPolicy for AllowAll {
    fn check(&self) -> Result<(), String> {
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target<'a> {
    /// A profile this import creates; its id must be unused.
    New(&'a str),
    /// A profile the user already has.
    Existing(&'a str),
}

impl Target<'_> {
    pub fn profile_id(&self) -> &str {
        match self {
            Self::New(id) | Self::Existing(id) => id,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ImportError {
    #[error("Importing cookies from {source_id} failed: {reason}.")]
    Failed {
        source_id: &'static str,
        reason: &'static str,
        kind: Reason,
    },
    /// The machine's managed policy forbids it; the text is the policy's sentence.
    #[error("{0}")]
    Policy(String),
}

impl ImportError {
    fn failed(source: BrowserImportSourceId, kind: Reason) -> Self {
        Self::Failed {
            source_id: source_name(source),
            reason: reason_name(kind),
            kind,
        }
    }

    pub fn reason(&self) -> Reason {
        match self {
            Self::Failed { kind, .. } => *kind,
            Self::Policy(_) => Reason::ReadFailed,
        }
    }
}

pub fn source_name(id: BrowserImportSourceId) -> &'static str {
    match id {
        BrowserImportSourceId::Chrome => "chrome",
        BrowserImportSourceId::Edge => "edge",
        BrowserImportSourceId::Brave => "brave",
        BrowserImportSourceId::Vivaldi => "vivaldi",
        BrowserImportSourceId::Opera => "opera",
        BrowserImportSourceId::Arc => "arc",
        BrowserImportSourceId::Helium => "helium",
        BrowserImportSourceId::Firefox => "firefox",
        BrowserImportSourceId::Zen => "zen",
        BrowserImportSourceId::Safari => "safari",
    }
}

pub fn reason_name(reason: Reason) -> &'static str {
    match reason {
        Reason::NotInstalled => "notInstalled",
        Reason::NeedsKeychainApproval => "needsKeychainApproval",
        Reason::KeychainItemMissing => "keychainItemMissing",
        Reason::NeedsFullDiskAccess => "needsFullDiskAccess",
        Reason::BrowserRunning => "browserRunning",
        Reason::UnsupportedPlatform => "unsupportedPlatform",
        Reason::KeychainUnavailable => "keychainUnavailable",
        Reason::UnknownSource => "unknownSource",
        Reason::UnknownSourceProfile => "unknownSourceProfile",
        Reason::SessionUnavailable => "sessionUnavailable",
        Reason::ProfileNotSaved => "profileNotSaved",
        Reason::ProfileLimitReached => "profileLimitReached",
        Reason::ReadFailed => "readFailed",
    }
}

fn key_reason(failure: KeyFailure) -> Reason {
    match failure {
        KeyFailure::NeedsKeychainApproval => Reason::NeedsKeychainApproval,
        KeyFailure::KeychainItemMissing => Reason::KeychainItemMissing,
        KeyFailure::KeychainUnavailable => Reason::KeychainUnavailable,
    }
}

fn unavailable_to_failure(
    reason: t3_contracts::browser_import::BrowserImportUnavailableReason,
) -> Reason {
    use t3_contracts::browser_import::BrowserImportUnavailableReason as U;
    match reason {
        U::NotInstalled => Reason::NotInstalled,
        U::NeedsKeychainApproval => Reason::NeedsKeychainApproval,
        U::KeychainItemMissing => Reason::KeychainItemMissing,
        U::NeedsFullDiskAccess => Reason::NeedsFullDiskAccess,
        U::BrowserRunning => Reason::BrowserRunning,
        U::UnsupportedPlatform => Reason::UnsupportedPlatform,
    }
}

/// A cookie the destination could not possibly take is skipped like one it rejected.
fn plausible(cookie: &ImportedCookie) -> bool {
    !cookie.name.is_empty()
        && !cookie.name.chars().any(char::is_control)
        && !cookie.value.expose().contains(['\0', '\r', '\n'])
        && !cookie.path.chars().any(char::is_control)
        && url::Url::parse(&cookie.url)
            .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.host_str().is_some())
}

fn cookie_host(url: &str) -> String {
    url::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .unwrap_or_else(|| url.to_owned())
}

pub struct BrowserImporter {
    context: PathContext,
    sink: Arc<dyn CookieSink>,
    keyring: Arc<dyn Keyring>,
    policy: Arc<dyn ImportPolicy>,
    running: Arc<Mutex<bool>>,
}

/// Held for the length of one import. A clone travels into every blocking task, so a cancelled
/// import keeps the slot until the work it started has ended.
struct Flight(Arc<Mutex<bool>>);
impl Flight {
    fn enter(running: &Arc<Mutex<bool>>) -> Option<Self> {
        let mut flag = running
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if *flag {
            return None;
        }
        *flag = true;
        Some(Self(running.clone()))
    }
}
impl Drop for Flight {
    fn drop(&mut self) {
        *self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = false;
    }
}

impl BrowserImporter {
    pub fn new(
        context: PathContext,
        sink: Arc<dyn CookieSink>,
        keyring: Arc<dyn Keyring>,
        policy: Arc<dyn ImportPolicy>,
    ) -> Self {
        Self {
            context,
            sink,
            keyring,
            policy,
            running: Arc::default(),
        }
    }

    /// `listSources`: every source, with its profiles when it can be imported from.
    pub async fn list_sources(&self) -> Vec<BrowserImportSource> {
        let context = self.context.clone();
        tokio::task::spawn_blocking(move || {
            SOURCES
                .iter()
                .map(|definition| {
                    let unavailable = unavailable_reason(definition, &context);
                    let profiles: Vec<BrowserImportSourceProfile> = if unavailable.is_none() {
                        list_source_profiles(definition, &context)
                    } else {
                        Vec::new()
                    };
                    BrowserImportSource {
                        id: definition.id,
                        name: TrimmedNonEmptyString(definition.name.to_owned()),
                        profiles,
                        unavailable: unavailable.map(Some),
                    }
                })
                .collect()
        })
        .await
        .unwrap_or_default()
    }

    pub async fn import(
        &self,
        input: &BrowserImportInput,
        target: Target<'_>,
    ) -> Result<BrowserImportResult, ImportError> {
        let source = input.source_id;
        let fail = |reason| ImportError::failed(source, reason);
        self.policy.check().map_err(ImportError::Policy)?;
        let definition = definition(source).ok_or_else(|| fail(Reason::UnknownSource))?;
        // One import at a time: two would race the keyring prompt and the destination.
        let flight =
            Arc::new(Flight::enter(&self.running).ok_or_else(|| fail(Reason::ReadFailed))?);

        let context = self.context.clone();
        let directory = input.source_profile_directory.0.clone();
        let blocking = flight.clone();
        let prepared = tokio::task::spawn_blocking(move || {
            let _flight = blocking;
            if let Some(reason) = unavailable_reason(definition, &context) {
                return Err(unavailable_to_failure(reason));
            }
            // The directory must be one the listing itself reports.
            let listed = list_source_profiles(definition, &context);
            let profile = listed
                .iter()
                .find(|profile| profile.directory.0 == directory)
                .ok_or(Reason::UnknownSourceProfile)?;
            let roots = open_roots(definition, &context);
            resolve_cookie_database(definition, &roots, &profile.directory.0)
                .ok()
                .flatten()
                .ok_or(Reason::ReadFailed)
        })
        .await
        .map_err(|_| fail(Reason::ReadFailed))?
        .map_err(fail)?;

        // The destination is checked before any secret is read from the keyring or the database.
        let profile_id = target.profile_id();
        if profile_id == INCOGNITO_BROWSER_PROFILE_ID
            || profile_id.is_empty()
            || profile_id.trim() != profile_id
        {
            return Err(fail(Reason::SessionUnavailable));
        }
        self.sink
            .prepare(target)
            .await
            .map_err(|_| fail(Reason::SessionUnavailable))?;
        let mut claim = Claim {
            sink: self.sink.as_ref(),
            profile_id: match target {
                Target::New(id) => Some(id),
                Target::Existing(_) => None,
            },
        };

        let read = self
            .read(
                definition.engine,
                definition.linux_secret_application,
                prepared,
                flight.clone(),
            )
            .await;
        let result = match read {
            Ok(read) => self.write(profile_id, read).await,
            Err(reason) => Err(reason),
        }
        .map_err(fail);
        let wrote_nothing = result
            .as_ref()
            .map_or(true, |written| written.imported == 0);
        if let Target::New(id) = target
            && wrote_nothing
        {
            self.sink.abandon(id).await;
        }
        claim.profile_id = None;
        result
    }

    async fn read(
        &self,
        engine: Engine,
        secret_application: Option<&'static str>,
        database: Pinned,
        flight: Arc<Flight>,
    ) -> Result<CookieRead, Reason> {
        let keyring = self.keyring.clone();
        tokio::task::spawn_blocking(move || {
            let _flight = flight;
            read_blocking(engine, secret_application, &database, keyring.as_ref())
        })
        .await
        .map_err(|_| Reason::ReadFailed)?
    }

    async fn write(
        &self,
        profile_id: &str,
        read: CookieRead,
    ) -> Result<BrowserImportResult, Reason> {
        if read.cookies.iter().any(plausible) && self.sink.open(profile_id).await.is_err() {
            self.sink.finish(profile_id).await;
            return Err(Reason::SessionUnavailable);
        }
        let mut imported = 0i64;
        let mut skipped = read.undecryptable as i64;
        let mut domains: BTreeSet<String> = read.undecryptable_hosts.iter().cloned().collect();
        let mut ordered: Vec<String> = read.undecryptable_hosts;
        for cookie in &read.cookies {
            let written = plausible(cookie) && self.sink.set(profile_id, cookie).await.is_ok();
            if written {
                imported += 1;
            } else {
                skipped += 1;
                let host = cookie_host(&cookie.url);
                if domains.insert(host.clone()) {
                    ordered.push(host);
                }
            }
        }
        // Writes settle in memory; flush before reporting a durable import.
        if imported > 0 {
            let _ = self.sink.flush(profile_id).await;
        }
        self.sink.finish(profile_id).await;
        ordered.truncate(MAX_SKIPPED_DOMAINS);
        Ok(BrowserImportResult {
            imported,
            skipped,
            skipped_domains: ordered,
        })
    }
}

/// A new profile [`CookieSink::prepare`] claimed, given back if the import is dropped before it
/// settles. Only a directory that is still empty goes; the import disarms it once it settled.
struct Claim<'a> {
    sink: &'a dyn CookieSink,
    profile_id: Option<&'a str>,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        if let Some(profile_id) = self.profile_id {
            self.sink.release_unused(profile_id);
        }
    }
}

fn read_blocking(
    engine: Engine,
    secret_application: Option<&'static str>,
    database: &Pinned,
    keyring: &dyn Keyring,
) -> Result<CookieRead, Reason> {
    match engine {
        Engine::Firefox => read_firefox(database).map_err(read_reason),
        Engine::Chromium => {
            let secret = match secret_application {
                Some(application) => match keyring.secret(application) {
                    Ok(secret) => Ok(secret),
                    // A missing or broken keyring must not block `v10`; an explicit denial,
                    // lock or cancellation stays a consent failure.
                    Err(KeyFailure::NeedsKeychainApproval) => {
                        return Err(Reason::NeedsKeychainApproval);
                    }
                    Err(other) => Err(other),
                },
                None => Ok(None),
            };
            read_chromium(database, &KeyMaterial::linux(secret)).map_err(read_reason)
        }
        Engine::Safari => Err(Reason::UnsupportedPlatform),
    }
}

fn read_reason(failure: ReadFailure) -> Reason {
    match failure {
        ReadFailure::ReadFailed => Reason::ReadFailed,
        ReadFailure::Key(key) => key_reason(key),
    }
}
