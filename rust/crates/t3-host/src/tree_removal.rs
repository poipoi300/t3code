//! Removing a folder tree without leaving its filesystem.
//!
//! `std::fs::remove_dir_all` deletes through whatever is mounted inside the tree. A dataset, an
//! `sshfs` or `rclone` mount, or a bind mount that sits in an ignored folder of a checkout is not
//! T3's to delete. Storage cleanup refuses a checkout with a mount inside it, from the server's
//! mount table, but a mount can appear after that scan. This walk is the second fence: it opens
//! every directory through its parent and compares the filesystem and the mount of the open
//! handle with the root's, so a mount in the way is refused before anything below it is touched.
//!
//! The comparison uses the device number and, on Linux, the mount id of the open handle
//! (`/proc/self/fdinfo`). A bind mount of the same filesystem keeps the device number, the mount
//! id does not. An unreadable mount id is an error, not a match.

use std::{
    io,
    path::{Path, PathBuf},
};

/// Why a tree was not removed.
#[derive(Debug)]
pub enum RemoveError {
    /// A different filesystem or mount lies at this path, which was left alone.
    Mounted(PathBuf),
    Io(io::Error),
}

impl From<io::Error> for RemoveError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Removes `path` and everything below it, and stops at the first directory that is on another
/// filesystem or mount than `path`. What was removed before that stays removed.
#[cfg(unix)]
pub fn remove_tree(path: &Path) -> Result<(), RemoveError> {
    use cap_std::{ambient_authority, fs::Dir};
    let root = Dir::open_ambient_dir(path, ambient_authority())?;
    let volume = Volume::of(&root)?;
    remove_children(&root, path, &volume)?;
    drop(root);
    std::fs::remove_dir(path)?;
    Ok(())
}

#[cfg(not(unix))]
pub fn remove_tree(path: &Path) -> Result<(), RemoveError> {
    Ok(std::fs::remove_dir_all(path)?)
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
    fn of(dir: &cap_std::fs::Dir) -> io::Result<Self> {
        use cap_std::fs::MetadataExt;
        Ok(Self {
            device: dir.dir_metadata()?.dev(),
            mount: mount_id(dir)?,
        })
    }
}

#[cfg(target_os = "linux")]
fn mount_id(dir: &cap_std::fs::Dir) -> io::Result<Option<u64>> {
    use std::os::fd::AsRawFd;
    let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", dir.as_raw_fd()))?;
    info.lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .and_then(|id| id.trim().parse().ok())
        .map(Some)
        .ok_or_else(|| io::Error::other("the mount of an open directory could not be read"))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn mount_id(_: &cap_std::fs::Dir) -> io::Result<Option<u64>> {
    Ok(None)
}

#[cfg(unix)]
fn remove_children(
    dir: &cap_std::fs::Dir,
    path: &Path,
    volume: &Volume,
) -> Result<(), RemoveError> {
    use cap_fs_ext::DirExt;
    // The names are read first: unlinking while reading a directory may skip entries.
    let mut children = Vec::new();
    for entry in dir.entries()? {
        let entry = entry?;
        children.push((entry.file_name(), entry.file_type()?.is_dir()));
    }
    for (name, is_dir) in children {
        if !is_dir {
            dir.remove_file(&name)?;
            continue;
        }
        let child_path = path.join(&name);
        let child = dir.open_dir_nofollow(&name)?;
        if Volume::of(&child)? != *volume {
            return Err(RemoveError::Mounted(child_path));
        }
        remove_children(&child, &child_path, volume)?;
        drop(child);
        dir.remove_dir(&name)?;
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
            Err(RemoveError::Mounted(at)) => assert_eq!(at, tree.join("sub/data")),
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
            Err(RemoveError::Mounted(at)) => assert_eq!(at, tree.join("data")),
            other => panic!("expected a refusal at the bind mount, got {other:?}"),
        }
        assert!(outside.join("precious").exists());
        std::fs::write(base.join("ran"), "").unwrap();
    }
}
