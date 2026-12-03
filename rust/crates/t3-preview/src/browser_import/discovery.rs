//! Finding installed browsers and their profiles.
//!
//! Ports `listSourceProfiles`, `isSourceInstalled`, `isSourceRunning` and `unavailableReason`.
//! Everything is read below the source's known roots through [`Root`]; names that the browser's
//! own metadata supplies are only ever *looked up* there, never trusted as paths.
use super::{
    confine::{Pinned, Refusal, Root},
    cookies::count_cookies,
    lock,
    sources::{
        Engine, PathContext, SourceDefinition, cookie_database_candidates, lexical_normalize,
    },
};
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, Visitor},
};
use std::{
    collections::BTreeSet,
    path::{Path, PathBuf},
};
use t3_contracts::browser_import::{BrowserImportSourceProfile, BrowserImportUnavailableReason};

/// `Local State` and `profiles.ini` are a few kilobytes; a megabyte or more is not one.
const MAX_METADATA_BYTES: u64 = 8 * 1024 * 1024;
/// A browser keeps a handful of profiles. This only stops a hostile directory listing.
const MAX_PROFILES: usize = 256;

/// A profile as found on disk: its listing entry plus where it really is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    /// The wire `directory`: relative to the root, or absolute for an alternate install.
    pub directory: String,
    pub name: String,
}

struct OrderedEntries(Vec<(String, Option<String>)>);

impl<'de> Deserialize<'de> for OrderedEntries {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Entries;
        #[derive(Deserialize)]
        struct Info {
            #[serde(default)]
            name: Option<String>,
        }
        impl<'de> Visitor<'de> for Entries {
            type Value = OrderedEntries;
            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a map")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut entries = Vec::new();
                while let Some(key) = map.next_key::<String>()? {
                    let info: Option<Info> = map.next_value()?;
                    entries.push((key, info.and_then(|info| info.name)));
                    if entries.len() > MAX_PROFILES {
                        return Err(serde::de::Error::custom("too many profiles"));
                    }
                }
                Ok(OrderedEntries(entries))
            }
        }
        deserializer.deserialize_map(Entries)
    }
}

#[derive(Deserialize)]
struct LocalState {
    profile: Option<LocalProfile>,
}
#[derive(Deserialize)]
struct LocalProfile {
    info_cache: Option<OrderedEntries>,
}

/// Browser metadata is user-writable; reject traversal segments before resolving paths.
pub fn is_safe_profile_directory(directory: &str) -> bool {
    !directory.is_empty()
        && directory != "."
        && directory != ".."
        && !directory.contains(['/', '\\', '\0'])
}

/// A relative directory as listed: the root itself is ".", never the empty string.
fn dot_if_empty(path: PathBuf) -> String {
    if path.as_os_str().is_empty() {
        ".".to_owned()
    } else {
        path.to_string_lossy().into_owned()
    }
}

/// A directory for the Firefox profile at `candidate`. `IsRelative=0` profiles are accepted only
/// inside a known root: an absolute path in `profiles.ini` is not enough to be read.
fn firefox_directory(
    roots: &[Root],
    root: &Root,
    candidate: &str,
    is_relative: bool,
) -> Option<String> {
    if candidate.contains('\0') {
        return None;
    }
    let path = Path::new(candidate);
    if is_relative {
        if path.is_absolute() {
            return None;
        }
        let resolved = lexical_normalize(&root.configured().join(path));
        resolved.strip_prefix(root.configured()).ok()?;
        // An alternate install keeps absolute paths so reads and locks use that installation.
        return Some(if root.is_primary() {
            // `path.normalize(".")` is ".": the profile is the root itself.
            dot_if_empty(lexical_normalize(path))
        } else {
            resolved.to_string_lossy().into_owned()
        });
    }
    if !path.is_absolute() {
        return None;
    }
    let normal = lexical_normalize(path);
    roots
        .iter()
        .find_map(|known| known.relative(&normal).map(|relative| (known, relative)))
        .map(|(known, relative)| {
            // Profiles under the primary root stay relative, as TypeScript lists them.
            if known.is_primary() && known.configured() == root.configured() {
                dot_if_empty(relative)
            } else {
                normal.to_string_lossy().into_owned()
            }
        })
}

/// `parseFirefoxProfiles`: `Install*` sections select defaults, not profiles.
pub fn parse_firefox_profiles(ini: &str, roots: &[Root], root: &Root) -> Vec<Profile> {
    #[derive(Default)]
    struct Block {
        name: Option<String>,
        path: Option<String>,
        is_relative: Option<String>,
    }
    fn flush(block: Option<Block>, roots: &[Root], root: &Root, out: &mut Vec<Profile>) {
        let Some(block) = block else {
            return;
        };
        let Some(candidate) = block.path.filter(|path| !path.is_empty()) else {
            return;
        };
        let relative = match block.is_relative.as_deref() {
            None | Some("1") => true,
            Some("0") => false,
            Some(_) => return,
        };
        if let Some(directory) = firefox_directory(roots, root, &candidate, relative) {
            let name = block
                .name
                .map(|name| name.trim().to_owned())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| directory.clone());
            out.push(Profile { directory, name });
        }
    }
    let mut profiles = Vec::new();
    let mut current: Option<Block> = None;
    for raw in ini.lines() {
        let line = raw.trim();
        if line.starts_with('[') {
            flush(current.take(), roots, root, &mut profiles);
            let is_profile = line.len() > "[Profile]".len() - 1
                && line[..line.len()]
                    .to_ascii_lowercase()
                    .starts_with("[profile")
                && line.ends_with(']')
                && line["[profile".len()..line.len() - 1]
                    .bytes()
                    .all(|byte| byte.is_ascii_digit())
                && line.len() > "[profile]".len();
            current = is_profile.then(Block::default);
            continue;
        }
        let Some(block) = current.as_mut() else {
            continue;
        };
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let value = value.trim().to_owned();
        match key.trim().to_ascii_lowercase().as_str() {
            "name" => block.name = Some(value),
            "path" => block.path = Some(value),
            "isrelative" => block.is_relative = Some(value),
            _ => {}
        }
        if profiles.len() > MAX_PROFILES {
            break;
        }
    }
    flush(current, roots, root, &mut profiles);
    profiles.truncate(MAX_PROFILES);
    profiles
}

/// The roots that exist for a source, in listing order.
pub fn open_roots(definition: &SourceDefinition, context: &PathContext) -> Vec<Root> {
    definition
        .roots(context)
        .iter()
        .enumerate()
        .filter_map(|(index, path)| Root::open(path, index == 0))
        .collect()
}

/// A listed directory as a path below `root`. A relative one belongs to the primary root only;
/// an absolute one (an alternate install) must lie inside the root it is looked up in.
fn relative_in(root: &Root, directory: &str) -> Option<(PathBuf, bool)> {
    let path = Path::new(directory);
    if path.is_absolute() {
        root.relative(path).map(|relative| (relative, true))
    } else {
        root.is_primary().then(|| (path.to_path_buf(), false))
    }
}

/// The cookie database of a listed profile, resolved inside whichever root holds it.
pub fn resolve_cookie_database(
    definition: &SourceDefinition,
    roots: &[Root],
    directory: &str,
) -> Result<Option<Pinned>, Refusal> {
    for root in roots {
        let Some((relative, _)) = relative_in(root, directory) else {
            continue;
        };
        // The profile directory itself must be a real directory below this root.
        match root.dir(&relative) {
            Ok(_) => {}
            Err(Refusal::Missing) => continue,
            Err(other) => return Err(other),
        }
        for candidate in cookie_database_candidates(definition.engine) {
            let mut path = relative.clone();
            path.extend(candidate.iter());
            match root.pin(&path) {
                Ok(found) => return Ok(Some(found)),
                Err(Refusal::Missing) => {}
                Err(other) => return Err(other),
            }
        }
    }
    Ok(None)
}

fn with_counts(
    definition: &SourceDefinition,
    roots: &[Root],
    profiles: Vec<Profile>,
) -> Vec<BrowserImportSourceProfile> {
    profiles
        .into_iter()
        .map(|profile| {
            let count = resolve_cookie_database(definition, roots, &profile.directory)
                .ok()
                .flatten()
                .and_then(|database| {
                    count_cookies(&database, definition.engine == Engine::Firefox)
                });
            BrowserImportSourceProfile {
                directory: t3_contracts::base_schemas::TrimmedNonEmptyString(profile.directory),
                name: t3_contracts::base_schemas::TrimmedNonEmptyString(profile.name),
                cookie_count: count.map(Some),
            }
        })
        .collect()
}

fn list_chromium(definition: &SourceDefinition, roots: &[Root]) -> Vec<Profile> {
    let Some(root) = roots.first() else {
        return Vec::new();
    };
    let declared: Vec<Profile> = root
        .pin(Path::new("Local State"))
        .ok()
        .and_then(|file| file.read_bounded(MAX_METADATA_BYTES).ok())
        .and_then(|bytes| serde_json::from_slice::<LocalState>(&bytes).ok())
        .and_then(|state| state.profile?.info_cache)
        .map(|entries| {
            entries
                .0
                .into_iter()
                .filter(|(directory, _)| is_safe_profile_directory(directory))
                .map(|(directory, name)| Profile {
                    name: name
                        .map(|name| name.trim().to_owned())
                        .filter(|name| !name.is_empty())
                        .unwrap_or_else(|| directory.clone()),
                    directory,
                })
                .collect()
        })
        .unwrap_or_default();
    // A declared profile that is a symlink (or leads through one) is dropped; a stale one that is
    // simply missing is kept, as TypeScript lists it.
    let declared: Vec<Profile> = declared
        .into_iter()
        .filter(|profile| {
            !matches!(
                root.dir(Path::new(&profile.directory)),
                Err(Refusal::Escapes)
            )
        })
        .collect();
    if !declared.is_empty() {
        return declared;
    }
    let mut found = Vec::new();
    for entry in read_dir_names(root.configured()) {
        if !is_safe_profile_directory(&entry) {
            continue;
        }
        if resolve_cookie_database(definition, roots, &entry)
            .ok()
            .flatten()
            .is_some()
        {
            found.push(Profile {
                name: entry.clone(),
                directory: entry,
            });
        }
    }
    found
}

fn read_dir_names(directory: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().into_string().ok())
        .take(4096)
        .collect();
    names.sort();
    names
}

fn list_firefox_in(definition: &SourceDefinition, roots: &[Root], root: &Root) -> Vec<Profile> {
    let declared = root
        .pin(Path::new("profiles.ini"))
        .ok()
        .and_then(|file| file.read_bounded(MAX_METADATA_BYTES).ok())
        .map(|bytes| parse_firefox_profiles(&String::from_utf8_lossy(&bytes), roots, root))
        .unwrap_or_default();
    // Declared profiles may be stale or never launched; scan for unlisted stores if none has a
    // cookie database.
    let with_database: Vec<Profile> = declared
        .into_iter()
        .filter(|profile| {
            resolve_cookie_database(definition, std::slice::from_ref(root), &profile.directory)
                .ok()
                .flatten()
                .is_some()
                || (Path::new(&profile.directory).is_absolute()
                    && resolve_cookie_database(definition, roots, &profile.directory)
                        .ok()
                        .flatten()
                        .is_some())
        })
        .collect();
    if !with_database.is_empty() {
        return with_database;
    }
    read_dir_names(root.configured())
        .into_iter()
        .filter(|entry| is_safe_profile_directory(entry))
        .map(|entry| {
            let directory = if root.is_primary() {
                entry.clone()
            } else {
                root.configured()
                    .join(&entry)
                    .to_string_lossy()
                    .into_owned()
            };
            Profile {
                name: entry,
                directory,
            }
        })
        .filter(|profile| {
            resolve_cookie_database(definition, std::slice::from_ref(root), &profile.directory)
                .ok()
                .flatten()
                .is_some()
        })
        .collect()
}

/// Profiles of a source, with each listed once. Alternate-root profiles keep absolute paths so
/// cookie reads and locks use the right installation.
pub fn list_profiles(definition: &SourceDefinition, roots: &[Root]) -> Vec<Profile> {
    match definition.engine {
        Engine::Safari => Vec::new(),
        Engine::Chromium => list_chromium(definition, roots),
        Engine::Firefox => {
            let mut seen = BTreeSet::new();
            let mut profiles = Vec::new();
            for root in roots {
                for profile in list_firefox_in(definition, roots, root) {
                    let absolute = if Path::new(&profile.directory).is_absolute() {
                        lexical_normalize(Path::new(&profile.directory))
                    } else {
                        lexical_normalize(&root.configured().join(&profile.directory))
                    };
                    if seen.insert(absolute.clone()) {
                        profiles.push(if root.is_primary() {
                            profile
                        } else {
                            Profile {
                                directory: absolute.to_string_lossy().into_owned(),
                                ..profile
                            }
                        });
                    }
                }
            }
            profiles.truncate(MAX_PROFILES);
            profiles
        }
    }
}

pub fn list_source_profiles(
    definition: &SourceDefinition,
    context: &PathContext,
) -> Vec<BrowserImportSourceProfile> {
    let roots = open_roots(definition, context);
    let profiles = list_profiles(definition, &roots);
    with_counts(definition, &roots, profiles)
}

/// A cookie database is required: installers create empty directories.
pub fn is_installed(definition: &SourceDefinition, context: &PathContext) -> bool {
    let roots = open_roots(definition, context);
    list_profiles(definition, &roots).iter().any(|profile| {
        resolve_cookie_database(definition, &roots, &profile.directory)
            .ok()
            .flatten()
            .is_some()
    })
}

pub fn is_running(definition: &SourceDefinition, context: &PathContext) -> bool {
    let roots = open_roots(definition, context);
    match definition.engine {
        Engine::Safari => false,
        Engine::Chromium => roots.first().is_some_and(|root| {
            lock::chromium_singleton_is_held(root.configured(), &lock::hostname())
        }),
        Engine::Firefox => {
            let addresses = lock::local_addresses();
            list_profiles(definition, &roots).iter().any(|profile| {
                roots.iter().any(|root| {
                    let Some((relative, _)) = relative_in(root, &profile.directory) else {
                        return false;
                    };
                    root.dir(&relative).is_ok_and(|directory| {
                        lock::firefox_profile_is_held(&directory, &addresses)
                    })
                })
            })
        }
    }
}

/// Why a source cannot be imported from right now, if it cannot.
pub fn unavailable_reason(
    definition: &SourceDefinition,
    context: &PathContext,
) -> Option<BrowserImportUnavailableReason> {
    if !definition.supported(context) {
        return Some(BrowserImportUnavailableReason::UnsupportedPlatform);
    }
    if !is_installed(definition, context) {
        return Some(BrowserImportUnavailableReason::NotInstalled);
    }
    if is_running(definition, context) {
        return Some(BrowserImportUnavailableReason::BrowserRunning);
    }
    None
}
