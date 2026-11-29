//! Removing a folder tree without leaving its filesystem.
//!
//! `std::fs::remove_dir_all` deletes through whatever is mounted inside the tree. A dataset, an
//! `sshfs` or `rclone` mount, or a bind mount that sits in an ignored folder of a checkout is not
//! T3's to delete. Storage cleanup refuses a checkout with a mount inside it, from the server's
//! mount table, but a mount can appear after that scan. This walk is the second fence: it opens
//! every directory through its parent and compares the filesystem and the mount of the open
//! handle with the root's, so a mount in the way is refused before anything below it is touched.
//!
//! The walk is iterative and holds a fixed handful of open directories however deep the tree is,
//! so a deep tree cannot overflow the stack of the thread it runs on or run out of descriptors.
//!
//! The comparison uses the device number and, on Linux, the mount id of the open handle
//! (`/proc/self/fdinfo`). A bind mount of the same filesystem keeps the device number, the mount
//! id does not. An unreadable mount id is an error, not a match.

use std::{
    io,
    path::{Path, PathBuf},
};

/// How many levels of folders a tree may have. Deeper trees are not removed: a walk needs memory
/// and time for every level, and nothing T3 manages is anywhere near this deep.
const MAX_DEPTH: usize = 100_000;

/// Why a tree was not removed. `removed` says whether the walk had already deleted anything: a
/// stop before the first deletion left the tree whole, a later one left it partly removed.
#[derive(Debug)]
pub enum RemoveError {
    /// A different filesystem or mount lies at this path, which was left alone.
    Mounted {
        path: PathBuf,
        removed: bool,
    },
    /// The tree has more than `limit` levels; the walk stopped at the first folder past it.
    TooDeep {
        limit: usize,
        removed: bool,
    },
    Io(io::Error),
}

impl From<io::Error> for RemoveError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Removes `path` and everything below it, and stops at the first directory that is on another
/// filesystem or mount than `path`. What was removed before that stays removed.
///
/// `path` itself is opened through its parent without following links, so a folder swapped for a
/// symbolic link is an error and its target is never touched.
#[cfg(unix)]
pub fn remove_tree(path: &Path) -> Result<(), RemoveError> {
    walk(path, MAX_DEPTH)
}

#[cfg(not(unix))]
pub fn remove_tree(path: &Path) -> Result<(), RemoveError> {
    Ok(std::fs::remove_dir_all(path)?)
}

/// What a directory is, to notice one that is not the folder the walk went through.
#[cfg(unix)]
#[derive(PartialEq, Eq, Clone, Copy)]
struct Identity {
    device: u64,
    inode: u64,
}

/// The filesystem and mount a directory handle is on.
#[cfg(unix)]
#[derive(PartialEq, Eq)]
struct Volume {
    device: u64,
    mount: Option<u64>,
}

#[cfg(unix)]
impl Volume {
    fn of(dir: &std::fs::File) -> io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            device: dir.metadata()?.dev(),
            mount: mount_id(dir)?,
        })
    }
}

#[cfg(unix)]
fn identity(dir: &std::fs::File) -> io::Result<Identity> {
    use std::os::unix::fs::MetadataExt;
    let metadata = dir.metadata()?;
    Ok(Identity {
        device: metadata.dev(),
        inode: metadata.ino(),
    })
}

#[cfg(target_os = "linux")]
fn mount_id(dir: &std::fs::File) -> io::Result<Option<u64>> {
    use std::os::fd::AsRawFd;
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", dir.as_raw_fd()))?;
    info.lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .and_then(|id| id.trim().parse().ok())
        .map(Some)
        .ok_or_else(|| io::Error::other("the mount of an open directory could not be read"))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn mount_id(_: &std::fs::File) -> io::Result<Option<u64>> {
    Ok(None)
}

/// One folder on the way down: who it is, what it is called in its parent, what is left in it.
#[cfg(unix)]
struct Frame {
    identity: Identity,
    name: std::ffi::OsString,
    /// Files first, then folders, each by name: the last entry is removed next, so folders go
    /// before the files beside them and a mount in the way is met before anything near it is
    /// deleted.
    pending: Vec<(std::ffi::OsString, bool)>,
}

#[cfg(unix)]
fn open_dir(parent: &std::fs::File, name: &std::ffi::OsStr) -> io::Result<std::fs::File> {
    use rustix::fs::{Mode, OFlags, openat};
    Ok(openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )?
    .into())
}

#[cfg(unix)]
fn list(dir: &std::fs::File) -> io::Result<Vec<(std::ffi::OsString, bool)>> {
    use rustix::fs::{AtFlags, Dir, FileType, statat};
    use std::os::unix::ffi::OsStringExt;
    // The names are read first: unlinking while reading a directory may skip entries.
    let mut entries = Dir::read_from(dir)?;
    let mut children = Vec::new();
    while let Some(entry) = entries.read() {
        let entry = entry?;
        let name = entry.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let is_dir = match entry.file_type() {
            FileType::Directory => true,
            FileType::Unknown => {
                FileType::from_raw_mode(statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?.st_mode)
                    == FileType::Directory
            }
            _ => false,
        };
        children.push((
            std::ffi::OsString::from_vec(name.to_bytes().to_vec()),
            is_dir,
        ));
    }
    children.sort_by(|a, b| (a.1, &a.0).cmp(&(b.1, &b.0)));
    Ok(children)
}

/// The path of the folder the walk is in, for reports.
#[cfg(unix)]
fn located(root: &Path, stack: &[Frame]) -> PathBuf {
    stack
        .iter()
        .skip(1)
        .fold(root.to_owned(), |path, frame| path.join(&frame.name))
}

/// An iterative walk. Only the folder it is in, and for a moment its parent, are open, however
/// deep the tree is: the way back up is `..`, accepted only when it is the folder the walk came
/// down through, and every removal goes through such a handle.
#[cfg(unix)]
fn walk(path: &Path, max_depth: usize) -> Result<(), RemoveError> {
    use rustix::fs::{AtFlags, Mode, OFlags, open, unlinkat};
    use std::ffi::OsStr;
    let parent_path = match path.parent() {
        Some(parent) if parent.as_os_str().is_empty() => Path::new("."),
        Some(parent) => parent,
        None => return Err(io::Error::from(io::ErrorKind::InvalidInput).into()),
    };
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?;
    let parent: std::fs::File = open(
        parent_path,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(io::Error::from)?
    .into();
    let mut current = open_dir(&parent, name)?;
    let volume = Volume::of(&current)?;
    let mut stack = vec![Frame {
        identity: identity(&current)?,
        name: name.to_owned(),
        pending: list(&current)?,
    }];
    let mut removed = false;
    while let Some(top) = stack.last_mut() {
        match top.pending.pop() {
            Some((name, false)) => {
                unlinkat(&current, name.as_os_str(), AtFlags::empty()).map_err(io::Error::from)?;
                removed = true;
            }
            Some((name, true)) => {
                if stack.len() >= max_depth {
                    return Err(RemoveError::TooDeep {
                        limit: max_depth,
                        removed,
                    });
                }
                let child = open_dir(&current, &name)?;
                if Volume::of(&child)? != volume {
                    return Err(RemoveError::Mounted {
                        path: located(path, &stack).join(&name),
                        removed,
                    });
                }
                let frame = Frame {
                    identity: identity(&child)?,
                    name,
                    pending: list(&child)?,
                };
                stack.push(frame);
                current = child;
            }
            None => {
                let Some(done) = stack.pop() else { break };
                let Some(above) = stack.last() else {
                    unlinkat(&parent, done.name.as_os_str(), AtFlags::REMOVEDIR)
                        .map_err(io::Error::from)?;
                    return Ok(());
                };
                let up = open_dir(&current, OsStr::new(".."))?;
                if identity(&up)? != above.identity {
                    return Err(io::Error::other(
                        "a folder moved while its tree was being removed",
                    )
                    .into());
                }
                unlinkat(&up, done.name.as_os_str(), AtFlags::REMOVEDIR)
                    .map_err(io::Error::from)?;
                removed = true;
                current = up;
            }
        }
    }
    Ok(())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;
    use std::process::Command;

    /// Set in the child that runs the namespace half of a test.
    const BASE: &str = "T3_TREE_REMOVAL_TEST_BASE";

    #[test]
    fn a_tree_is_removed_with_its_links_but_not_what_they_point_to() {
        let temp = tempfile::tempdir().unwrap();
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(outside.join("kept")).unwrap();
        std::fs::write(outside.join("kept/file"), "x").unwrap();
        let tree = temp.path().join("tree");
        std::fs::create_dir_all(tree.join("a/b")).unwrap();
        std::fs::write(tree.join("a/b/file"), "x").unwrap();
        std::fs::write(tree.join("top"), "x").unwrap();
        symlink(&outside, tree.join("a/link")).unwrap();
        symlink("missing", tree.join("dangling")).unwrap();
        remove_tree(&tree).unwrap();
        assert!(!tree.exists());
        assert!(outside.join("kept/file").exists());
    }

    #[test]
    fn a_missing_tree_is_an_error() {
        let temp = tempfile::tempdir().unwrap();
        assert!(matches!(
            remove_tree(&temp.path().join("absent")),
            Err(RemoveError::Io(_))
        ));
    }

    /// Runs this test binary's `inner` test in a rootless user and mount namespace, where the test
    /// can mount. `false` when this host does not allow that.
    fn in_new_namespace(inner: &str, base: &Path) -> bool {
        let (a, b) = (base.join("probe-a"), base.join("probe-b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let probe = Command::new("unshare")
            .args(["-Urm", "mount", "--bind"])
            .arg(&a)
            .arg(&b)
            .output();
        if !probe.is_ok_and(|out| out.status.success()) {
            eprintln!("skipped: this host does not allow `unshare -Urm` and a bind mount");
            return false;
        }
        let output = Command::new("unshare")
            .arg("-Urm")
            .arg(std::env::current_exe().unwrap())
            .args(["--exact", inner, "--nocapture", "--test-threads=1"])
            .env(BASE, base)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(base.join("ran").exists(), "the namespace half did not run");
        true
    }

    fn mount(args: &[&str], source: &str, target: &Path) {
        let status = Command::new("mount")
            .args(args)
            .arg(source)
            .arg(target)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "mount {args:?} {source} {}",
            target.display()
        );
    }

    #[test]
    fn a_mount_in_the_way_is_not_deleted_through() {
        let temp = tempfile::tempdir().unwrap();
        in_new_namespace(
            "tree_removal::tests::a_mount_in_the_way_is_not_deleted_through_inside",
            temp.path(),
        );
    }

    #[test]
    fn a_mount_in_the_way_is_not_deleted_through_inside() {
        let Some(base) = std::env::var_os(BASE).map(PathBuf::from) else {
            return;
        };
        // Another filesystem inside the tree: the device number differs.
        let tree = base.join("device");
        std::fs::create_dir_all(tree.join("sub/data")).unwrap();
        mount(&["-t", "tmpfs"], "tmpfs", &tree.join("sub/data"));
        std::fs::write(tree.join("sub/data/precious"), "x").unwrap();
        match remove_tree(&tree) {
            Err(RemoveError::Mounted { path, removed }) => {
                assert_eq!(path, tree.join("sub/data"));
                assert!(!removed, "nothing was deleted before the mount");
            }
            other => panic!("expected a refusal at the mount, got {other:?}"),
        }
        assert!(tree.join("sub/data/precious").exists());
        // The same filesystem bound inside the tree: the device number is the same, the mount
        // is not.
        let outside = base.join("outside");
        let tree = base.join("bound");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("precious"), "x").unwrap();
        std::fs::create_dir_all(tree.join("data")).unwrap();
        mount(&["--bind"], outside.to_str().unwrap(), &tree.join("data"));
        match remove_tree(&tree) {
            Err(RemoveError::Mounted { path, .. }) => assert_eq!(path, tree.join("data")),
            other => panic!("expected a refusal at the bind mount, got {other:?}"),
        }
        assert!(outside.join("precious").exists());
        // Folders are walked before the files beside them, and later names first. `z` is
        // removed whole, then the walk meets the mount in `a`: the tree is partly removed.
        let tree = base.join("partial");
        std::fs::create_dir_all(tree.join("a/data")).unwrap();
        std::fs::create_dir_all(tree.join("z")).unwrap();
        std::fs::write(tree.join("z/file"), "x").unwrap();
        std::fs::write(tree.join("top"), "x").unwrap();
        mount(&["--bind"], outside.to_str().unwrap(), &tree.join("a/data"));
        match remove_tree(&tree) {
            Err(RemoveError::Mounted { path, removed }) => {
                assert_eq!(path, tree.join("a/data"));
                assert!(removed, "`z` was deleted before the mount");
            }
            other => panic!("expected a refusal at the bind mount, got {other:?}"),
        }
        assert!(!tree.join("z").exists());
        assert!(tree.join("top").exists());
        assert!(outside.join("precious").exists());
        std::fs::write(base.join("ran"), "").unwrap();
    }

    #[test]
    fn a_symlink_in_place_of_the_root_is_not_followed() {
        let temp = tempfile::tempdir().unwrap();
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(outside.join("sub")).unwrap();
        std::fs::write(outside.join("precious"), "x").unwrap();
        std::fs::write(outside.join("sub/precious"), "x").unwrap();
        let link = temp.path().join("tree");
        symlink(&outside, &link).unwrap();
        assert!(matches!(remove_tree(&link), Err(RemoveError::Io(_))));
        assert!(outside.join("precious").exists());
        assert!(outside.join("sub/precious").exists());
        assert!(link.is_symlink());
    }

    #[test]
    fn a_path_without_a_parent_or_a_name_is_refused() {
        for path in ["/", "..", "a/.."] {
            assert!(
                matches!(remove_tree(Path::new(path)), Err(RemoveError::Io(_))),
                "{path}"
            );
        }
    }

    /// `levels` folders nested in `root`, a file at every thousandth, built through open handles
    /// because the path of the deepest folder is longer than the system allows.
    fn deep_tree(root: &Path, levels: usize) {
        use rustix::fs::{CWD, Mode, OFlags, mkdirat, openat};
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
        std::fs::create_dir_all(root).unwrap();
        let mut dir = openat(CWD, root, flags, Mode::empty()).unwrap();
        for level in 0..levels {
            mkdirat(&dir, "d", Mode::RWXU).unwrap();
            if level % 1000 == 0 {
                drop(
                    openat(
                        &dir,
                        "file",
                        OFlags::CREATE | OFlags::WRONLY | OFlags::CLOEXEC,
                        Mode::RUSR | Mode::WUSR,
                    )
                    .unwrap(),
                );
            }
            dir = openat(&dir, "d", flags, Mode::empty()).unwrap();
        }
    }

    /// A tree far deeper than the stack of a test thread allows a recursive walk, and far more
    /// levels than the descriptors this process may have open.
    /// Removes a deep tree that a failing test left behind: the temp folder's own delete is
    /// recursive and would abort the test binary.
    struct Tidy(PathBuf);
    impl Drop for Tidy {
        fn drop(&mut self) {
            let _ = Command::new("rm").arg("-rf").arg(&self.0).status();
        }
    }

    #[test]
    fn a_very_deep_tree_is_removed_with_a_few_open_descriptors() {
        let temp = tempfile::tempdir().unwrap();
        let _tidy = Tidy(temp.path().join("tree"));
        let output = Command::new("sh")
            .args([
                "-c",
                "ulimit -n 40 && exec \"$0\" --exact \"$1\" --nocapture --test-threads=1",
            ])
            .arg(std::env::current_exe().unwrap())
            .arg("tree_removal::tests::a_very_deep_tree_inner")
            .env(BASE, temp.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{:?}\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            temp.path().join("ran").exists(),
            "the inner test did not run"
        );
    }

    #[test]
    fn a_very_deep_tree_inner() {
        let Some(base) = std::env::var_os(BASE).map(PathBuf::from) else {
            return;
        };
        let tree = base.join("tree");
        deep_tree(&tree, 30_000);
        remove_tree(&tree).unwrap();
        assert!(!tree.exists());
        std::fs::write(base.join("ran"), "").unwrap();
    }

    #[test]
    fn a_tree_past_the_depth_limit_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        // Folders go first, later names first: `a` is the deep one and `z` the shallow one.
        let whole = temp.path().join("whole");
        deep_tree(&whole.join("a"), 60);
        std::fs::write(whole.join("top"), "x").unwrap();
        match walk(&whole, 50) {
            Err(RemoveError::TooDeep { limit: 50, removed }) => {
                assert!(!removed, "nothing is deleted before the limit is met");
            }
            other => panic!("expected the depth limit, got {other:?}"),
        }
        assert!(whole.join("top").exists());
        assert!(walk(&whole, 70).is_ok());
        assert!(!whole.exists());
        let partly = temp.path().join("partly");
        deep_tree(&partly.join("a"), 60);
        std::fs::create_dir_all(partly.join("z")).unwrap();
        std::fs::write(partly.join("z/file"), "x").unwrap();
        match walk(&partly, 50) {
            Err(RemoveError::TooDeep { removed, .. }) => {
                assert!(removed, "`z` was deleted before the deep folder");
            }
            other => panic!("expected the depth limit, got {other:?}"),
        }
        assert!(!partly.join("z").exists());
        assert!(partly.join("a").exists());
    }
}
