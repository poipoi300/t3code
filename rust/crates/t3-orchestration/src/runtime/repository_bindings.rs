//! The file the server keeps each scope's repository binding in (t3-git H-1).
//!
//! History is unbounded. A missing folder or deleted link can return with a different
//! repository, so its saved history still matters. More saved spellings increase the cost
//! of decoding and rewriting the whole file under the shared lock.
use crate::{
    api::RepositoryBindingStore,
    error::{Error, Result},
    ports::checkpoints_forks::checkpoint_restore_safety::canonicalize_missing,
};
use async_trait::async_trait;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, MapAccess, SeqAccess, Visitor},
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fmt,
    io::Write,
    path::{Component, Path, PathBuf},
};

/// The file format's version; a binding's content changes with t3-git's identity (re-review 4
/// F4), and the version changes with it. Version 2 adds `aliases` (lane 46).
const VERSION: u64 = 2;
/// Version 1 kept a copy of the record under every spelling a folder was saved with. It is read
/// as records without aliases, preserving exact-spelling lookup on upgrade. Those copies cannot be
/// turned into aliases: a copy does not say where its spelling pointed when it was saved, and
/// treating a retargeted link as an alias would accept its new target. So a link spelling whose
/// version 1 copy went stale keeps it until the folder is trusted again under that spelling.
const FIRST_VERSION: u64 = 1;

/// `{"version": 2, "bindings": {folder: binding}, "aliases": {spelling: folder}}` under the
/// server's state directory. Every read goes to the file under a lock shared with other servers
/// on the same state directory, and every write re-reads it under an exclusive lock and replaces
/// it atomically (re-review 4 L2).
///
/// A folder's record is saved under its canonical path. A spelling that is not canonical is
/// saved as an alias naming the folder it resolved to then, as `830348c610` did, so the saved
/// spelling keeps its history when its link is retargeted or its folder replaced by a link,
/// and a later save of that folder reaches it. A spelling through a link also saves its lexically
/// normalized form, which equivalent spellings share. A lookup checks the exact spelling and the
/// canonical folder before inferring a match from the normalized spelling. Spellings with a
/// parent component are not normalized, since `..` can cross a symlink.
/// An alias takes precedence over a record at the same key, so replacing a link with a folder
/// preserves its history even through a fresh spelling until the folder is saved again. Aliases
/// point directly to records, keeping them tied to the original folder's history.
pub struct FileRepositoryBindings {
    path: PathBuf,
}

impl FileRepositoryBindings {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

fn failure(detail: impl Into<String>) -> Error {
    Error::Service {
        operation: "repository-bindings",
        detail: detail.into(),
    }
}

struct Keys {
    given: String,
    relative: Option<String>,
    normalized: Option<String>,
    canonical: String,
}

fn keys(scope: &Path) -> Result<Keys> {
    let text = |path: &Path| {
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| failure("Folder paths must be valid Unicode."))
    };
    let absolute = std::path::absolute(scope)?;
    // A relative scope is keyed by its absolute spelling: a relative key does not record the
    // working directory it was saved from.
    let (given, relative) = if scope.is_absolute() {
        (text(scope)?, None)
    } else {
        (text(&absolute)?, Some(text(scope)?))
    };
    // A parent component can cross a symlink. Keep that spelling exact.
    let normalized = if scope.components().any(|part| part == Component::ParentDir) {
        None
    } else {
        Some(text(&absolute.components().collect::<PathBuf>())?)
    };
    Ok(Keys {
        given,
        relative,
        normalized,
        canonical: text(&canonicalize_missing(scope)?)?,
    })
}

#[derive(Deserialize)]
struct FileVersion {
    version: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct BindingFile {
    version: u64,
    bindings: BTreeMap<String, Value>,
    aliases: BTreeMap<String, String>,
    // Version 1 copies under spellings that are not canonical. A copy does not say which folder
    // its spelling resolved to, so it cannot become an alias.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    legacy_bindings: BTreeMap<String, Value>,
}

impl Default for BindingFile {
    fn default() -> Self {
        Self {
            version: VERSION,
            bindings: BTreeMap::new(),
            aliases: BTreeMap::new(),
            legacy_bindings: BTreeMap::new(),
        }
    }
}

impl BindingFile {
    fn at_spelling(&self, spelling: &str) -> Option<&Value> {
        self.aliases
            .get(spelling)
            .and_then(|folder| self.bindings.get(folder))
            .or_else(|| self.bindings.get(spelling))
            .or_else(|| self.legacy_bindings.get(spelling))
    }

    fn get(&self, keys: &Keys) -> Option<Value> {
        // Only version 1 relative keys answer their exact relative spelling, as before. Relative
        // alias keys from `830348c610` stay inert: the lookups below use absolute spellings.
        keys.relative
            .as_deref()
            .and_then(|spelling| self.legacy_bindings.get(spelling))
            .or_else(|| self.at_spelling(&keys.given))
            .or_else(|| self.at_spelling(&keys.canonical))
            .or_else(|| {
                keys.normalized
                    .as_deref()
                    .filter(|spelling| *spelling != keys.given)
                    .and_then(|spelling| self.at_spelling(spelling))
            })
            .cloned()
    }

    fn put(&mut self, keys: Keys, binding: Value) {
        let canonical = Path::new(&keys.canonical);
        let normalized = keys.normalized.as_deref().map(Path::new);
        let equivalent = |spelling: &str| {
            let path = Path::new(spelling);
            path == canonical || normalized == Some(path)
        };
        // Explicit trust supersedes every equivalent spelling. Each resolves to this folder now,
        // so it becomes an alias of its record rather than an unseen spelling, which a later
        // retarget would answer from the new target. Older files can hold raw aliases and
        // version 1 copies under such spellings. The folder's own path holds its record.
        for (spelling, record) in std::mem::take(&mut self.legacy_bindings) {
            if equivalent(&spelling) {
                self.aliases.insert(spelling, keys.canonical.clone());
            } else if spelling != keys.given && keys.relative.as_ref() != Some(&spelling) {
                self.legacy_bindings.insert(spelling, record);
            }
        }
        self.aliases.remove(&keys.canonical);
        for (spelling, folder) in &mut self.aliases {
            if equivalent(spelling) {
                folder.clone_from(&keys.canonical);
            }
        }

        if let Some(normalized) = keys
            .normalized
            .filter(|spelling| *spelling != keys.canonical)
        {
            self.aliases.insert(normalized, keys.canonical.clone());
        }
        if keys.given != keys.canonical {
            self.aliases.insert(keys.given, keys.canonical.clone());
        }
        self.bindings.insert(keys.canonical, binding);
    }
}

/// Compare the raw spelling to its components. Path equality ignores redundant separators
/// and some dot components. A previously canonical path can now be missing or be a link.
fn structurally_canonical(key: &str) -> bool {
    let path = Path::new(key);
    path.is_absolute()
        && !path.components().any(|part| part == Component::ParentDir)
        && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
}

/// V2 binding records are opaque JSON, including arrays and nested objects. Check keys
/// during deserialization, before a JSON object can discard a repeated field.
struct UniqueJson(Value);

impl<'de> Deserialize<'de> for UniqueJson {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct JsonVisitor;

        impl<'de> Visitor<'de> for JsonVisitor {
            type Value = UniqueJson;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("JSON with unique object keys")
            }

            fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson(Value::Null))
            }

            fn visit_bool<E: de::Error>(self, value: bool) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson(value.into()))
            }

            fn visit_i64<E: de::Error>(self, value: i64) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson(value.into()))
            }

            fn visit_u64<E: de::Error>(self, value: u64) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson(value.into()))
            }

            fn visit_f64<E: de::Error>(self, value: f64) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson(value.into()))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<Self::Value, E> {
                Ok(UniqueJson(value.into()))
            }

            fn visit_seq<A: SeqAccess<'de>>(
                self,
                mut seq: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut values = Vec::new();
                while let Some(UniqueJson(value)) = seq.next_element()? {
                    values.push(value);
                }
                Ok(UniqueJson(Value::Array(values)))
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                mut map: A,
            ) -> std::result::Result<Self::Value, A::Error> {
                let mut values = serde_json::Map::new();
                while let Some(key) = map.next_key::<String>()? {
                    if values.contains_key(&key) {
                        return Err(de::Error::custom(format!("duplicate key {key:?}")));
                    }
                    let UniqueJson(value) = map.next_value()?;
                    values.insert(key, value);
                }
                Ok(UniqueJson(Value::Object(values)))
            }
        }

        deserializer.deserialize_any(JsonVisitor)
    }
}

fn read(path: &Path) -> Result<BindingFile> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(BindingFile::default());
        }
        Err(error) => return Err(error.into()),
    };
    // Decode the version without collapsing duplicate version fields. A v2 file with a
    // second version field must never get sent to the legacy decoder.
    let FileVersion { version } = serde_json::from_slice(&bytes)?;
    if version == FIRST_VERSION {
        let file: Value = serde_json::from_slice(&bytes)?;
        if file.get("aliases").is_some() || file.get("legacy_bindings").is_some() {
            return Err(failure(
                "The version 1 repository bindings file contains version 2 fields.",
            ));
        }
        let bindings: BTreeMap<String, Value> = serde_json::from_value(file["bindings"].clone())?;
        let (bindings, legacy_bindings) = bindings
            .into_iter()
            .partition(|(key, _)| structurally_canonical(key));
        return Ok(BindingFile {
            bindings,
            legacy_bindings,
            ..BindingFile::default()
        });
    }
    if version != VERSION {
        return Err(failure(format!(
            "The repository bindings file has version {version}, which this version of T3 Code cannot \
             read. Update T3 Code rather than deleting the file: without it, every folder's \
             current repository would be trusted again."
        )));
    }
    let UniqueJson(file) = serde_json::from_slice(&bytes)?;
    let entries: BindingFile = serde_json::from_value(file)?;
    if let Some(key) = entries
        .bindings
        .keys()
        .find(|key| !structurally_canonical(key))
    {
        return Err(failure(format!(
            "The repository bindings file contains a noncanonical binding key {key:?}."
        )));
    }
    if entries.aliases.contains_key("") {
        return Err(failure(
            "The repository bindings file contains an empty alias key.",
        ));
    }
    if let Some(key) = entries
        .legacy_bindings
        .keys()
        .find(|key| structurally_canonical(key))
    {
        return Err(failure(format!(
            "The repository bindings file contains a canonical key {key:?} among legacy spellings."
        )));
    }
    // Written together, so an alias without its record means the file was damaged. Answering
    // the spelling's current target instead would follow a retargeted link.
    if let Some(spelling) = entries
        .aliases
        .iter()
        .find_map(|(spelling, folder)| (!entries.bindings.contains_key(folder)).then_some(spelling))
    {
        return Err(failure(format!(
            "The repository bindings file names no record for {spelling}."
        )));
    }
    Ok(entries)
}

/// Runs `work` holding the bindings lock file, shared or exclusive.
fn locked<T>(file: &Path, exclusive: bool, work: impl FnOnce() -> Result<T>) -> Result<T> {
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(file.with_extension("lock"))?;
    if exclusive {
        lock.lock()?;
    } else {
        lock.lock_shared()?;
    }
    work()
}

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| failure(error.to_string()))?
}

#[async_trait]
impl RepositoryBindingStore for FileRepositoryBindings {
    async fn get(&self, scope: &Path) -> Result<Option<Value>> {
        let keys = keys(scope)?;
        let path = self.path.clone();
        blocking(move || locked(&path, false, || Ok(read(&path)?.get(&keys)))).await
    }

    async fn put(&self, scope: &Path, binding: Value) -> Result<()> {
        let keys = keys(scope)?;
        let path = self.path.clone();
        blocking(move || {
            locked(&path, true, || {
                let mut entries = read(&path)?;
                entries.put(keys, binding);
                let temporary = path.with_extension("json.tmp");
                let mut file = std::fs::File::create(&temporary)?;
                file.write_all(&serde_json::to_vec_pretty(&entries)?)?;
                file.sync_all()?;
                drop(file);
                std::fs::rename(&temporary, &path)?;
                Ok(())
            })
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Re-review 4 L1: a binding saved under one spelling of a folder is found under another,
    /// also by a fresh store (after a restart).
    #[tokio::test]
    async fn a_binding_is_found_under_another_spelling_of_its_folder() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let folder = temp.path().join("Work");
        std::fs::create_dir(&folder)?;
        let path = temp.path().join("bindings.json");
        FileRepositoryBindings::new(path.clone())
            .put(&folder, json!({"saved": true}))
            .await?;
        let mut spellings = vec![folder.join(""), folder.join("."), folder.clone()];
        if cfg!(windows) {
            spellings.push(PathBuf::from(folder.to_string_lossy().to_lowercase()));
            spellings.push(std::fs::canonicalize(&folder)?);
        }
        let store = FileRepositoryBindings::new(path);
        for spelling in spellings {
            assert_eq!(
                store.get(&spelling).await?,
                Some(json!({"saved": true})),
                "{spelling:?}"
            );
        }
        Ok(())
    }

    /// Lane 46: a folder first saved through a link (a symlinked home or temp folder) and saved
    /// again under its real path, as a clone or `git init` does, answers the new record under
    /// both spellings. The link's own record used to win and hid the update.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_save_under_the_real_path_reaches_a_link_to_the_folder() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let real = temp.path().join("real").join("web");
        std::fs::create_dir_all(&real)?;
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(temp.path().join("real"), &link)?;
        let via_link = link.join("web");
        let store = FileRepositoryBindings::new(temp.path().join("bindings.json"));
        store.put(&via_link, json!("first seen empty")).await?;
        store.put(&real, json!("cloned")).await?;
        assert_eq!(store.get(&via_link).await?, Some(json!("cloned")));
        assert_eq!(store.get(&real).await?, Some(json!("cloned")));
        // And the other way: opened by its real path, then through the link.
        store.put(&via_link, json!("trusted")).await?;
        assert_eq!(store.get(&real).await?, Some(json!("trusted")));
        Ok(())
    }

    /// A link retargeted after its folder was saved keeps answering the old folder's record,
    /// which refuses the new target, even after the new target is saved in its own right. The
    /// same holds for a real folder replaced by a link, and a link replaced by a real folder.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_retargeted_spelling_keeps_the_record_that_refuses_it() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (a, b) = (temp.path().join("a"), temp.path().join("b"));
        std::fs::create_dir(&a)?;
        std::fs::create_dir(&b)?;
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&a, &link)?;
        let store = FileRepositoryBindings::new(temp.path().join("bindings.json"));
        store.put(&link, json!("a")).await?;
        std::fs::remove_file(&link)?;
        std::os::unix::fs::symlink(&b, &link)?;
        assert_eq!(store.get(&link).await?, Some(json!("a")));
        store.put(&b, json!("b")).await?;
        assert_eq!(store.get(&link).await?, Some(json!("a")));
        assert_eq!(store.get(&b).await?, Some(json!("b")));
        // Trusting through the link itself rebinds it.
        store.put(&link, json!("b again")).await?;
        assert_eq!(store.get(&link).await?, Some(json!("b again")));
        assert_eq!(store.get(&b).await?, Some(json!("b again")));

        // A link replaced by a real folder.
        std::fs::remove_file(&link)?;
        std::fs::create_dir(&link)?;
        assert_eq!(store.get(&link).await?, Some(json!("b again")));
        store.put(&link, json!("own")).await?;
        assert_eq!(store.get(&link).await?, Some(json!("own")));

        // A real folder replaced by a link.
        let folder = temp.path().canonicalize()?.join("folder");
        std::fs::create_dir(&folder)?;
        store.put(&folder, json!("folder")).await?;
        let through = temp.path().join("through");
        std::os::unix::fs::symlink(&folder, &through)?;
        store.put(&through, json!("through")).await?;
        std::fs::remove_dir(&folder)?;
        std::os::unix::fs::symlink(&a, &folder)?;
        store.put(&a, json!("a again")).await?;
        assert_eq!(store.get(&folder).await?, Some(json!("through")));
        // Trusting the replaced folder by name does not carry a link saved through it along.
        store.put(&folder, json!("folder again")).await?;
        assert_eq!(store.get(&folder).await?, Some(json!("folder again")));
        assert_eq!(store.get(&through).await?, Some(json!("through")));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_save_through_a_fresh_link_reaches_a_former_alias_key() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let original = root.join("original");
        let replaced = root.join("replaced");
        let fresh = root.join("fresh");
        std::fs::create_dir(&original)?;
        std::os::unix::fs::symlink(&original, &replaced)?;
        let store = FileRepositoryBindings::new(root.join("bindings.json"));
        store.put(&replaced, json!("original")).await?;
        std::fs::remove_file(&replaced)?;
        std::fs::create_dir(&replaced)?;
        std::os::unix::fs::symlink(&replaced, &fresh)?;
        assert_eq!(store.get(&fresh).await?, Some(json!("original")));

        store.put(&fresh, json!("replacement")).await?;
        assert_eq!(store.get(&fresh).await?, Some(json!("replacement")));
        assert_eq!(store.get(&replaced).await?, Some(json!("replacement")));
        assert_eq!(store.get(&original).await?, Some(json!("original")));
        Ok(())
    }

    /// A file written in the first format is read as it was: each saved spelling is found first,
    /// then the canonical path.
    #[tokio::test]
    async fn a_first_format_file_is_read_as_before() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (given, other) = (temp.path().join("given"), temp.path().join("other"));
        std::fs::create_dir(&given)?;
        std::fs::create_dir(&other)?;
        let path = temp.path().join("bindings.json");
        let text = |p: &Path| p.to_str().unwrap().to_owned();
        std::fs::write(
            &path,
            serde_json::to_vec(&json!({"version": 1, "bindings": {
                text(&given): "given",
                text(&std::fs::canonicalize(&other)?): "other",
            }}))?,
        )?;
        let store = FileRepositoryBindings::new(path);
        assert_eq!(store.get(&given).await?, Some(json!("given")));
        assert_eq!(store.get(&other.join(".")).await?, Some(json!("other")));
        store.put(&other, json!("updated")).await?;
        assert_eq!(store.get(&given).await?, Some(json!("given")));
        assert_eq!(store.get(&other).await?, Some(json!("updated")));
        Ok(())
    }

    /// A version 1 copy under a link spelling keeps answering its old folder's record after the
    /// link is retargeted, also once the new target is saved. A stale copy is replaced by saving
    /// under the link spelling itself (trusting the folder as the project names it), not by a
    /// save under the real path.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_first_format_link_copy_is_kept_until_saved_through_the_link() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let (a, b) = (temp.path().join("a"), temp.path().join("b"));
        std::fs::create_dir(&a)?;
        std::fs::create_dir(&b)?;
        let link = temp.path().join("link");
        std::os::unix::fs::symlink(&a, &link)?;
        let text = |p: &Path| p.to_str().unwrap().to_owned();
        let path = temp.path().join("bindings.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&json!({"version": 1, "bindings": {
                text(&link): "a", text(&std::fs::canonicalize(&a)?): "a",
            }}))?,
        )?;
        let store = FileRepositoryBindings::new(path);
        std::fs::remove_file(&link)?;
        std::os::unix::fs::symlink(&b, &link)?;
        store.put(&b, json!("b")).await?;
        assert_eq!(store.get(&link).await?, Some(json!("a")));
        // Pointed back at `a`, a save under the real path leaves the copy stale ...
        std::fs::remove_file(&link)?;
        std::os::unix::fs::symlink(&a, &link)?;
        store
            .put(&std::fs::canonicalize(&a)?, json!("cloned"))
            .await?;
        assert_eq!(store.get(&link).await?, Some(json!("a")));
        // ... and a save through the link replaces it.
        store.put(&link, json!("trusted")).await?;
        assert_eq!(store.get(&link).await?, Some(json!("trusted")));
        assert_eq!(store.get(&a).await?, Some(json!("trusted")));
        Ok(())
    }

    /// A file this version cannot read, or one whose alias lost its record, fails closed.
    #[tokio::test]
    async fn a_newer_or_damaged_file_fails_closed() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let folder = temp.path().join("folder");
        std::fs::create_dir(&folder)?;
        let path = temp.path().join("bindings.json");
        let store = FileRepositoryBindings::new(path.clone());
        std::fs::write(&path, r#"{"version": 3, "bindings": {}}"#)?;
        assert!(store.get(&folder).await.is_err());
        assert!(store.put(&folder, json!("x")).await.is_err());
        let text = |p: &Path| p.to_str().unwrap().to_owned();
        std::fs::write(
            &path,
            serde_json::to_vec(&json!({"version": 2,
                "bindings": {text(&std::fs::canonicalize(&folder)?): "kept"},
                "aliases": {text(&temp.path().join("gone")): text(&temp.path().join("missing"))},
            }))?,
        )?;
        assert!(store.get(&folder).await.is_err());
        assert!(store.put(&folder, json!("x")).await.is_err());
        Ok(())
    }

    async fn assert_malformed_refused(bytes: &str, scope: &Path, path: &Path) -> Result<()> {
        std::fs::write(path, bytes)?;
        let store = FileRepositoryBindings::new(path.to_path_buf());
        let read = store.get(scope).await;
        assert_eq!(std::fs::read(path)?, bytes.as_bytes());
        let write = store.put(scope, json!("replacement")).await;
        assert!(
            read.is_err() && write.is_err(),
            "{bytes}: {read:?}, {write:?}"
        );
        assert_eq!(std::fs::read(path)?, bytes.as_bytes());
        assert!(!path.with_extension("json.tmp").exists());
        Ok(())
    }

    #[tokio::test]
    async fn first_format_with_aliases_refuses_reads_and_writes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        assert_malformed_refused(
            r#"{"version":1,"bindings":{},"aliases":{"/link":"/folder"}}"#,
            temp.path(),
            &temp.path().join("bindings.json"),
        )
        .await
    }

    #[tokio::test]
    async fn first_format_with_legacy_bindings_refuses_reads_and_writes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        assert_malformed_refused(
            r#"{"version":1,"bindings":{},"legacy_bindings":null}"#,
            temp.path(),
            &temp.path().join("bindings.json"),
        )
        .await
    }

    #[tokio::test]
    async fn unknown_top_level_field_refuses_reads_and_writes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        assert_malformed_refused(
            r#"{"version":2,"bindings":{},"aliases":{},"extra":{"kept":true}}"#,
            temp.path(),
            &temp.path().join("bindings.json"),
        )
        .await
    }

    #[tokio::test]
    async fn empty_alias_key_refuses_reads_and_writes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let root_text = root.to_str().unwrap();
        let bytes = json!({
            "version": 2, "bindings": { root_text: {"repository": null} },
            "aliases": { "": root_text },
        })
        .to_string();
        assert_malformed_refused(&bytes, &root, &root.join("bindings.json")).await
    }

    #[tokio::test]
    async fn relative_aliases_survive_writes_but_never_answer_lookups() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let saved = temp.path().canonicalize()?;
        let cwd = std::env::current_dir()?.canonicalize()?;
        let path = saved.join("bindings.json");
        let aliases = json!({".": saved});
        // The original V2 writer used the given spelling, even for a relative scope.
        std::fs::write(
            &path,
            serde_json::to_vec(&json!({
                "version": 2,
                "bindings": {saved.to_str().unwrap(): "old target", cwd.to_str().unwrap(): "cwd"},
                "aliases": aliases,
            }))?,
        )?;
        let store = FileRepositoryBindings::new(path.clone());
        assert_eq!(store.get(&saved).await?, Some(json!("old target")));
        assert_eq!(store.get(Path::new(".")).await?, Some(json!("cwd")));
        store.put(Path::new("."), json!("trusted cwd")).await?;
        assert_eq!(store.get(Path::new(".")).await?, Some(json!("trusted cwd")));
        let file: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        assert_eq!(file["aliases"], aliases);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn equivalent_spellings_share_the_latest_trust() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let folder = root.join("folder");
        std::fs::create_dir(&folder)?;
        let path = root.join("bindings.json");
        let store = FileRepositoryBindings::new(path.clone());
        store.put(&folder.join("."), json!("first")).await?;
        store.put(&folder, json!("trusted")).await?;
        for spelling in [folder.clone(), folder.join("."), folder.join("")] {
            assert_eq!(store.get(&spelling).await?, Some(json!("trusted")));
        }
        let file: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        assert_eq!(
            file["bindings"],
            json!({folder.to_str().unwrap(): "trusted"})
        );
        // The superseded spelling stays an alias of the trusted folder.
        assert_eq!(
            file["aliases"],
            json!({folder.join(".").to_str().unwrap(): folder})
        );
        assert!(file.get("legacy_bindings").is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_dotted_save_through_a_link_protects_the_replaced_folder() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let original = root.join("original");
        let replaced = root.join("replaced");
        let fresh = root.join("fresh");
        std::fs::create_dir(&original)?;
        std::os::unix::fs::symlink(&original, &replaced)?;
        let path = root.join("bindings.json");
        let store = FileRepositoryBindings::new(path.clone());
        let dotted = replaced.join(".");
        store.put(&dotted, json!("original")).await?;
        let file: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        // The exact spelling keeps its history even when the link now resolves to a saved folder.
        assert_eq!(
            file["aliases"],
            json!({dotted.to_str().unwrap(): original, replaced.to_str().unwrap(): original})
        );
        assert!(file.get("legacy_bindings").is_none());

        std::fs::remove_file(&replaced)?;
        std::fs::create_dir(&replaced)?;
        std::os::unix::fs::symlink(&replaced, &fresh)?;
        for spelling in [replaced.clone(), replaced.join("."), fresh.clone()] {
            assert_eq!(store.get(&spelling).await?, Some(json!("original")));
        }

        store.put(&fresh.join("."), json!("trusted")).await?;
        for spelling in [
            replaced.clone(),
            replaced.join("."),
            fresh.clone(),
            fresh.join("."),
        ] {
            assert_eq!(store.get(&spelling).await?, Some(json!("trusted")));
        }
        assert_eq!(store.get(&original).await?, Some(json!("original")));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_saved_dotted_link_keeps_its_history_when_retargeted() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let original = root.join("pa");
        let redirected = root.join("pb");
        let link = root.join("k");
        std::fs::create_dir(&original)?;
        std::fs::create_dir(&redirected)?;
        std::os::unix::fs::symlink(&original, &link)?;
        let store = FileRepositoryBindings::new(root.join("bindings.json"));
        let dotted = link.join(".");
        store.put(&dotted, json!("pa via k/.")).await?;
        store.put(&redirected, json!("pb via pb")).await?;

        std::fs::remove_file(&link)?;
        std::os::unix::fs::symlink(&redirected, &link)?;
        assert_eq!(store.get(&dotted).await?, Some(json!("pa via k/.")));
        assert_eq!(store.get(&link).await?, Some(json!("pa via k/.")));
        assert_eq!(store.get(&redirected).await?, Some(json!("pb via pb")));
        Ok(())
    }

    /// The exact saved spelling of a real folder keeps its history after the folder is replaced
    /// by a link to a folder with its own record, as in version 1 and `830348c610`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_saved_folder_spelling_keeps_its_history_when_the_folder_becomes_a_link() -> Result<()>
    {
        for saved_as in ["pa/", "pa/.", "pa//", "./pa"] {
            let temp = tempfile::tempdir()?;
            let root = temp.path().canonicalize()?;
            let original = root.join("pa");
            let redirected = root.join("pb");
            std::fs::create_dir(&original)?;
            std::fs::create_dir(&redirected)?;
            let store = FileRepositoryBindings::new(root.join("bindings.json"));
            let spelling = PathBuf::from(format!("{}/{saved_as}", root.display()));
            store.put(&spelling, json!("pa")).await?;
            store.put(&redirected, json!("pb")).await?;

            std::fs::remove_dir(&original)?;
            std::os::unix::fs::symlink(&redirected, &original)?;
            assert_eq!(
                store.get(&spelling).await?,
                Some(json!("pa")),
                "saved as {saved_as}"
            );
            assert_eq!(store.get(&original).await?, Some(json!("pa")));
            assert_eq!(store.get(&redirected).await?, Some(json!("pb")));

            store.put(&original, json!("trusted")).await?;
            assert_eq!(
                store.get(&spelling).await?,
                Some(json!("trusted")),
                "saved as {saved_as}"
            );
        }
        Ok(())
    }

    /// A spelling superseded by an explicit trust through an equivalent spelling keeps naming
    /// the trusted folder, so it still refuses after the folder becomes a link to a folder with
    /// its own record, as in version 1 and `830348c610`.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_superseded_spelling_keeps_the_trusted_folders_history() -> Result<()> {
        for (saved_as, trusted_as) in [("pa/.", "pa"), ("pa/", "pa/."), ("pa//", "./pa")] {
            let temp = tempfile::tempdir()?;
            let root = temp.path().canonicalize()?;
            let original = root.join("pa");
            let redirected = root.join("pb");
            std::fs::create_dir(&original)?;
            std::fs::create_dir(&redirected)?;
            let store = FileRepositoryBindings::new(root.join("bindings.json"));
            let saved = PathBuf::from(format!("{}/{saved_as}", root.display()));
            store.put(&saved, json!("first")).await?;
            let trusted = PathBuf::from(format!("{}/{trusted_as}", root.display()));
            store.put(&trusted, json!("trusted")).await?;
            store.put(&redirected, json!("pb")).await?;

            std::fs::remove_dir(&original)?;
            std::os::unix::fs::symlink(&redirected, &original)?;
            for spelling in [&saved, &trusted, &original] {
                assert_eq!(
                    store.get(spelling).await?,
                    Some(json!("trusted")),
                    "saved as {saved_as}, trusted as {trusted_as}, looked up as {spelling:?}"
                );
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn replacing_a_link_after_a_save_keeps_history_across_spellings() -> Result<()> {
        for saved_as in ["k/", "k", "k/.", "k//", "./k", "/k"] {
            let temp = tempfile::tempdir()?;
            let root = temp.path().canonicalize()?;
            let original = root.join("original");
            let link = root.join("k");
            std::fs::create_dir(&original)?;
            std::os::unix::fs::symlink(&original, &link)?;
            let store = FileRepositoryBindings::new(root.join("bindings.json"));
            let spelling = PathBuf::from(format!("{}/{saved_as}", root.display()));
            store.put(&spelling, json!("original")).await?;

            std::fs::remove_file(&link)?;
            std::fs::create_dir(&link)?;
            std::os::unix::fs::symlink(&link, root.join("fresh"))?;
            for looked_up_as in ["k", "k/.", "k/", "/k", "fresh", "fresh/."] {
                let scope = PathBuf::from(format!("{}/{looked_up_as}", root.display()));
                assert_eq!(
                    store.get(&scope).await?,
                    Some(json!("original")),
                    "saved as {saved_as}, looked up as {looked_up_as}",
                );
            }
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_unseen_spelling_prefers_the_resolved_folders_saved_record() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let parent = root.join("parent");
        let child = parent.join("child");
        let unseen = root.join("unseen");
        let link = root.join("link");
        std::fs::create_dir_all(&child)?;
        std::fs::create_dir(&unseen)?;
        std::os::unix::fs::symlink(&parent, &link)?;
        let store = FileRepositoryBindings::new(root.join("bindings.json"));
        store.put(&child, json!("child history")).await?;
        store.put(&link, json!("parent history")).await?;

        std::fs::remove_file(&link)?;
        std::os::unix::fs::symlink(&child, &link)?;
        let dotted = link.join(".");
        assert_eq!(store.get(&dotted).await?, Some(json!("child history")));
        assert_eq!(store.get(&link).await?, Some(json!("parent history")));

        std::fs::remove_file(&link)?;
        std::os::unix::fs::symlink(&unseen, &link)?;
        assert_eq!(store.get(&dotted).await?, Some(json!("parent history")));
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_dotted_trust_clears_the_resolved_folders_former_alias() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let original = root.join("original");
        let replaced = root.join("replaced");
        let fresh = root.join("fresh");
        std::fs::create_dir(&original)?;
        std::os::unix::fs::symlink(&original, &replaced)?;
        let path = root.join("bindings.json");
        let store = FileRepositoryBindings::new(path.clone());
        store.put(&replaced, json!("original")).await?;
        std::fs::remove_file(&replaced)?;
        std::fs::create_dir(&replaced)?;
        std::os::unix::fs::symlink(&replaced, &fresh)?;

        store.put(&fresh.join("."), json!("trusted")).await?;
        assert_eq!(store.get(&replaced).await?, Some(json!("trusted")));
        assert_eq!(store.get(&fresh).await?, Some(json!("trusted")));
        assert_eq!(store.get(&original).await?, Some(json!("original")));
        // The folder's own path holds its record, not an alias to it.
        let file: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        assert!(file["aliases"].get(replaced.to_str().unwrap()).is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_parent_spelling_tracks_trust_of_the_folder_it_resolved_to() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let other = root.join("other");
        let link = root.join("link");
        std::fs::create_dir_all(other.join("child"))?;
        std::os::unix::fs::symlink(other.join("child"), &link)?;
        let spelling = link.join("./..");
        let plain_parent_spelling = other.join("child/..");
        let path = root.join("bindings.json");
        let store = FileRepositoryBindings::new(path.clone());
        store.put(&root, json!("root")).await?;
        store.put(&spelling, json!("first")).await?;
        store.put(&spelling, json!("trusted")).await?;
        assert_eq!(store.get(&spelling).await?, Some(json!("trusted")));
        store
            .put(&plain_parent_spelling, json!("via child/.."))
            .await?;
        store.put(&other, json!("newer for the plain path")).await?;

        // Resolve the link before interpreting ".." and keep its historical target on retarget.
        std::fs::remove_file(&link)?;
        std::fs::create_dir(&link)?;
        assert_eq!(store.get(&root).await?, Some(json!("root")));
        for scope in [&spelling, &plain_parent_spelling, &other] {
            assert_eq!(
                store.get(scope).await?,
                Some(json!("newer for the plain path"))
            );
        }
        let file: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        assert_eq!(
            file["aliases"],
            json!({spelling.to_str().unwrap(): other, plain_parent_spelling.to_str().unwrap(): other}),
        );
        assert!(file.get("legacy_bindings").is_none());
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn explicit_trust_supersedes_an_equivalent_v1_copy() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let folder = temp.path().canonicalize()?.join("folder");
        std::fs::create_dir(&folder)?;
        let dotted = folder.join(".");
        let path = temp.path().join("bindings.json");
        let bytes = serde_json::to_vec(&json!({"version": 1, "bindings": {
            dotted.to_str().unwrap(): "copied", folder.to_str().unwrap(): "canonical",
        }}))?;
        std::fs::write(&path, bytes)?;
        let store = FileRepositoryBindings::new(path);
        assert_eq!(store.get(&dotted).await?, Some(json!("copied")));
        store.put(&folder, json!("trusted")).await?;
        assert_eq!(store.get(&dotted).await?, Some(json!("trusted")));

        // The copy's spelling now names the trusted folder, and keeps it after the folder is
        // replaced by a link to a folder with its own record.
        let redirected = folder.with_file_name("redirected");
        std::fs::create_dir(&redirected)?;
        store.put(&redirected, json!("redirected")).await?;
        std::fs::remove_dir(&folder)?;
        std::os::unix::fs::symlink(&redirected, &folder)?;
        assert_eq!(store.get(&dotted).await?, Some(json!("trusted")));
        Ok(())
    }

    #[tokio::test]
    async fn explicitly_trusting_a_relative_v1_spelling_refreshes_it() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let folder = std::env::current_dir()?.canonicalize()?;
        let path = temp.path().join("bindings.json");
        let bytes = serde_json::to_vec(&json!({"version": 1, "bindings": {
            ".": "legacy spelling", folder.to_str().unwrap(): "canonical",
        }}))?;
        std::fs::write(&path, bytes)?;
        let store = FileRepositoryBindings::new(path.clone());
        let spelling = Path::new(".");
        assert_eq!(store.get(spelling).await?, Some(json!("legacy spelling")));
        store.put(spelling, json!("trusted")).await?;
        assert_eq!(store.get(spelling).await?, Some(json!("trusted")));
        assert_eq!(store.get(&folder).await?, Some(json!("trusted")));
        let file: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        assert!(file.get("legacy_bindings").is_none());
        Ok(())
    }

    /// A version 1 copy under a `..` spelling is replaced, not kept beside the new alias, when
    /// that spelling is trusted again.
    #[tokio::test]
    async fn explicitly_trusting_a_parent_v1_spelling_replaces_its_copy() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        std::fs::create_dir(root.join("child"))?;
        let spelling = root.join("child/..");
        let path = root.join("bindings.json");
        let bytes = serde_json::to_vec(&json!({"version": 1, "bindings": {
            spelling.to_str().unwrap(): "old history",
        }}))?;
        std::fs::write(&path, bytes)?;
        let store = FileRepositoryBindings::new(path.clone());
        assert_eq!(store.get(&spelling).await?, Some(json!("old history")));
        store.put(&spelling, json!("trusted")).await?;
        assert_eq!(store.get(&spelling).await?, Some(json!("trusted")));
        let file: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        assert!(file.get("legacy_bindings").is_none());
        Ok(())
    }

    #[tokio::test]
    async fn duplicate_alias_keys_refuse_reads_and_writes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let alias = json!(root.join("link"));
        let (first, second) = (json!(root.join("first")), json!(root.join("second")));
        let bytes = format!(
            r#"{{"version":2,"bindings":{{{first}:"old",{second}:"new"}},"aliases":{{{alias}:{first},{alias}:{second}}}}}"#
        );
        assert_malformed_refused(&bytes, &root.join("link"), &root.join("bindings.json")).await
    }

    #[tokio::test]
    async fn duplicate_binding_keys_refuse_reads_and_writes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let key = json!(root);
        let bytes = format!(
            r#"{{"version":2,"bindings":{{{key}:"old",{key}:"replacement"}},"aliases":{{}}}}"#
        );
        assert_malformed_refused(&bytes, &root, &root.join("bindings.json")).await
    }

    #[tokio::test]
    async fn duplicate_top_level_keys_refuse_reads_and_writes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let file = temp.path().join("bindings.json");
        for bytes in [
            r#"{"version":2,"version":2,"bindings":{},"aliases":{}}"#,
            r#"{"version":2,"version":1,"bindings":{},"aliases":{}}"#,
            r#"{"version":2,"version":1,"bindings":{}}"#,
            r#"{"version":2,"bindings":{},"aliases":{},"extra":1,"extra":2}"#,
        ] {
            assert_malformed_refused(bytes, temp.path(), &file).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn duplicate_nested_keys_refuse_reads_and_writes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let key = json!(root);
        let bytes = format!(
            r#"{{"version":2,"bindings":{{{key}:{{"path":[{{"repository":null,"\u0072epository":{{}}}}]}}}},"aliases":{{}}}}"#
        );
        assert_malformed_refused(&bytes, &root, &root.join("bindings.json")).await
    }

    #[tokio::test]
    async fn noncanonical_binding_key_refuses_reads_and_writes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let separator = std::path::MAIN_SEPARATOR;
        let root_text = root.to_str().unwrap();
        for key in [
            format!("{root_text}{separator}."),
            format!("{root_text}{separator}.{separator}folder"),
            format!("{root_text}{separator}..{separator}folder"),
            format!("{root_text}{separator}{separator}folder"),
            "relative".to_owned(),
            String::new(),
        ] {
            let bytes = json!({
                "version": 2, "bindings": { key: {"repository": null} }, "aliases": {},
            })
            .to_string();
            assert_malformed_refused(&bytes, &root, &root.join("bindings.json")).await?;
        }
        Ok(())
    }

    #[tokio::test]
    async fn canonical_legacy_key_refuses_reads_and_writes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let bytes = json!({
            "version": 2, "bindings": {}, "aliases": {},
            "legacy_bindings": { root.to_str().unwrap(): {"repository": null} },
        })
        .to_string();
        assert_malformed_refused(&bytes, &root, &root.join("bindings.json")).await
    }

    #[tokio::test]
    async fn missing_alias_map_refuses_reads_and_writes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        assert_malformed_refused(
            r#"{"version":2,"bindings":{}}"#,
            temp.path(),
            &temp.path().join("bindings.json"),
        )
        .await
    }

    #[tokio::test]
    async fn missing_version_refuses_reads_and_writes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        assert_malformed_refused(
            r#"{"bindings":{},"aliases":{}}"#,
            temp.path(),
            &temp.path().join("bindings.json"),
        )
        .await
    }

    #[tokio::test]
    async fn a_saved_canonical_key_may_now_be_missing() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let folder = temp.path().join("formerly-present");
        std::fs::create_dir(&folder)?;
        let store = FileRepositoryBindings::new(temp.path().join("bindings.json"));
        store.put(&folder, json!("history")).await?;
        std::fs::remove_dir(&folder)?;
        store.put(temp.path(), json!("separate")).await?;
        assert_eq!(store.get(&folder).await?, Some(json!("history")));
        Ok(())
    }

    #[tokio::test]
    async fn noncanonical_first_format_spellings_survive_an_upgrade() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let folder = std::env::current_dir()?.canonicalize()?;
        let spelling = Path::new(".");
        let separate = temp.path().join("separate");
        let file = temp.path().join("bindings.json");
        let legacy = json!({"version": 1, "bindings": {
            ".": "legacy spelling",
            folder.to_str().unwrap(): "canonical",
        }});
        let bytes = serde_json::to_vec(&legacy)?;
        std::fs::write(&file, &bytes)?;
        let store = FileRepositoryBindings::new(file.clone());
        assert_eq!(store.get(spelling).await?, Some(json!("legacy spelling")));
        assert_eq!(store.get(&folder).await?, Some(json!("canonical")));
        assert_eq!(std::fs::read(&file)?, bytes);
        store.put(&separate, json!("separate")).await?;
        assert_eq!(store.get(spelling).await?, Some(json!("legacy spelling")));
        assert_eq!(store.get(&folder).await?, Some(json!("canonical")));
        assert_eq!(store.get(&separate).await?, Some(json!("separate")));
        Ok(())
    }

    /// Re-review 4 L2: two stores on one file (two servers on one state directory) keep each
    /// other's bindings, and a corrupt file fails closed.
    #[tokio::test]
    async fn stores_sharing_a_file_keep_each_others_bindings() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let path = temp.path().join("bindings.json");
        let (a, b) = (temp.path().join("a"), temp.path().join("b"));
        std::fs::create_dir(&a)?;
        std::fs::create_dir(&b)?;
        let first = FileRepositoryBindings::new(path.clone());
        let second = FileRepositoryBindings::new(path.clone());
        assert_eq!(first.get(&a).await?, None);
        second.put(&b, json!("b")).await?;
        first.put(&a, json!("a")).await?;
        assert_eq!(second.get(&a).await?, Some(json!("a")));
        let fresh = FileRepositoryBindings::new(path.clone());
        assert_eq!(fresh.get(&a).await?, Some(json!("a")));
        assert_eq!(fresh.get(&b).await?, Some(json!("b")));
        std::fs::write(&path, "not json")?;
        assert!(FileRepositoryBindings::new(path).get(&a).await.is_err());
        Ok(())
    }
}
