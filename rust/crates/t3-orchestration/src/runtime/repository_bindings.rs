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
/// as records without aliases, which answers every lookup as version 1 did. Those copies cannot be
/// turned into aliases: a copy does not say where its spelling pointed when it was saved, and
/// treating a retargeted link as an alias would accept its new target. So a link spelling whose
/// version 1 copy went stale keeps it until the folder is trusted again under that spelling.
const FIRST_VERSION: u64 = 1;

/// `{"version": 2, "bindings": {folder: binding}, "aliases": {spelling: folder}}` under the
/// server's state directory. Every read goes to the file under a lock shared with other servers
/// on the same state directory, and every write re-reads it under an exclusive lock and replaces
/// it atomically (re-review 4 L2).
///
/// A folder's record is saved under its canonical path. An absolute, structurally canonical
/// spelling through a link is saved as an alias naming the path it resolved to then, so a later
/// save for that folder reaches it. A lookup checks the given spelling before the canonical path.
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

/// A scope's spelling as given and its canonical path.
struct Keys {
    given: String,
    canonical: String,
}

fn keys(scope: &Path) -> Result<Keys> {
    let text = |path: &Path| {
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| failure("Folder paths must be valid Unicode."))
    };
    Ok(Keys {
        given: text(scope)?,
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
    // Keep noncanonical spellings verbatim, including V1 copies. Collapsing them onto another
    // spelling could replace a different historical record.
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
        self.at_spelling(&keys.given)
            .or_else(|| self.at_spelling(&keys.canonical))
            .cloned()
    }

    fn put(&mut self, keys: Keys, binding: Value) {
        self.aliases.remove(&keys.canonical);
        if keys.given != keys.canonical {
            if structurally_canonical(&keys.given) {
                // Other aliases can still point to the record at this spelling.
                self.aliases.insert(keys.given, keys.canonical.clone());
            } else {
                self.legacy_bindings.insert(keys.given, binding.clone());
            }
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
        .chain(entries.aliases.keys())
        .find(|key| !structurally_canonical(key))
    {
        return Err(failure(format!(
            "The repository bindings file contains a noncanonical binding or alias key {key:?}."
        )));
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
    async fn noncanonical_alias_key_refuses_reads_and_writes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let separator = std::path::MAIN_SEPARATOR;
        let root_text = root.to_str().unwrap();
        for alias in [
            "relative".to_owned(),
            format!("{root_text}{separator}."),
            format!("{root_text}{separator}..{separator}folder"),
            format!("{root_text}{separator}{separator}folder"),
        ] {
            let bytes = json!({
                "version": 2, "bindings": { root_text: {"repository": null} },
                "aliases": { alias: root_text },
            })
            .to_string();
            assert_malformed_refused(&bytes, &root, &root.join("bindings.json")).await?;
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_noncanonical_spelling_keeps_its_own_record() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let root = temp.path().canonicalize()?;
        let original = root.join("original");
        let replacement = root.join("replacement");
        let link = root.join("link");
        std::fs::create_dir(&original)?;
        std::fs::create_dir(&replacement)?;
        std::os::unix::fs::symlink(&original, &link)?;
        let spelling = link.join(".");
        let path = root.join("bindings.json");
        let store = FileRepositoryBindings::new(path.clone());
        store.put(&link, json!("original")).await?;
        std::fs::remove_file(&link)?;
        std::os::unix::fs::symlink(&replacement, &link)?;
        store.put(&spelling, json!("replacement")).await?;

        let file: Value = serde_json::from_slice(&std::fs::read(&path)?)?;
        assert_eq!(file["aliases"], json!({link.to_str().unwrap(): original}));
        assert_eq!(store.get(&link).await?, Some(json!("original")));
        assert_eq!(store.get(&spelling).await?, Some(json!("replacement")));
        assert_eq!(store.get(&replacement).await?, Some(json!("replacement")));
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
