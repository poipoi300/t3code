//! The file the server keeps each scope's repository binding in (t3-git H-1).
use crate::{
    api::RepositoryBindingStore,
    error::{Error, Result},
    ports::checkpoints_forks::checkpoint_restore_safety::canonicalize_missing,
};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    io::Write,
    path::{Path, PathBuf},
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
/// A folder's record is saved under its canonical path. A spelling that is not canonical (one
/// through a link, such as a symlinked home or temp folder) is saved as an alias naming the
/// canonical path it resolved to then, so a later save under any spelling of that folder reaches
/// it (lane 46). A lookup tries the spelling's alias, then a record saved under the spelling
/// itself, then its canonical path (L1). The first two come first so a folder swapped for a link,
/// or a link retargeted, still finds the binding that refuses it.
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

#[derive(Default, serde::Deserialize, serde::Serialize)]
struct Entries {
    bindings: BTreeMap<String, Value>,
    #[serde(default)]
    aliases: BTreeMap<String, String>,
}

impl Entries {
    fn get(&self, keys: &Keys) -> Option<Value> {
        self.aliases
            .get(&keys.given)
            .and_then(|folder| self.bindings.get(folder))
            .or_else(|| self.bindings.get(&keys.given))
            .or_else(|| self.bindings.get(&keys.canonical))
            .cloned()
    }

    fn put(&mut self, keys: Keys, binding: Value) {
        if keys.given == keys.canonical {
            self.aliases.remove(&keys.given);
        } else {
            // A record saved under this spelling itself (by version 1, or while it named a real
            // folder) stays: the alias is looked up first, and other aliases may name it.
            self.aliases.insert(keys.given, keys.canonical.clone());
        }
        self.bindings.insert(keys.canonical, binding);
    }
}

fn read(path: &Path) -> Result<Entries> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Entries::default());
        }
        Err(error) => return Err(error.into()),
    };
    let file: Value = serde_json::from_slice(&bytes)?;
    if file["version"] == json!(FIRST_VERSION) {
        return Ok(Entries {
            bindings: serde_json::from_value(file["bindings"].clone())?,
            aliases: BTreeMap::new(),
        });
    }
    if file["version"] != json!(VERSION) {
        return Err(failure(format!(
            "The repository bindings file has version {}, which this version of T3 Code cannot \
             read. Update T3 Code rather than deleting the file: without it, every folder's \
             current repository would be trusted again.",
            file["version"]
        )));
    }
    let entries: Entries = serde_json::from_value(file)?;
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
                file.write_all(&serde_json::to_vec_pretty(&json!({
                    "version": VERSION,
                    "bindings": entries.bindings,
                    "aliases": entries.aliases,
                }))?)?;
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
        let folder = temp.path().join("folder");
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
