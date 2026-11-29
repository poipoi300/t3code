//! Which running processes still use a folder.
//!
//! Storage cleanup must not delete a checkout that a process outside T3's own writer fences is
//! still using: a job a user started in a terminal with `nohup … &` survives the terminal, and so
//! do daemons an agent spawned and shells opened outside T3. Cleanup asks a [`ProcessInspector`]
//! right before it deletes, while it holds the checkout's permit.
//!
//! A scan is a snapshot. A process that starts afterwards, or one this user may not inspect,
//! is not seen. T3's own writers are kept out by the permit, not by this check.

use std::{
    io,
    path::{Path, PathBuf},
};

/// How a process holds a path inside the folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    WorkingDirectory,
    Root,
    Executable,
    OpenFile,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Occupant {
    pub pid: u32,
    pub hold: Hold,
    pub path: PathBuf,
}

/// A process table reader. Implementations are blocking and run off the async executor.
pub trait ProcessInspector: Send + Sync {
    /// The lowest-numbered process that holds `folder`, which is canonical, or a path inside it.
    /// Processes that cannot be inspected are skipped. A table that cannot be read at all is an
    /// error: cleanup treats it as "in use".
    fn find_occupant(&self, folder: &Path) -> io::Result<Option<Occupant>>;
}

/// The inspector for this platform: `/proc` on Linux, `sysinfo` elsewhere.
pub fn system_inspector() -> Box<dyn ProcessInspector> {
    #[cfg(target_os = "linux")]
    {
        Box::new(ProcFs::new())
    }
    #[cfg(not(target_os = "linux"))]
    {
        Box::new(Sysinfo)
    }
}

/// Canonicalizes `path` (a symbolic-link candidate resolves to its target) and asks `inspector`.
/// A folder that no longer exists has no occupant.
pub fn occupant_of(inspector: &dyn ProcessInspector, path: &Path) -> io::Result<Option<Occupant>> {
    match dunce::canonicalize(path) {
        Ok(folder) => inspector.find_occupant(&folder),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Reads `/proc/<pid>/{cwd,root,exe,fd/*}` with `readlink`.
///
/// The server's own descriptors are not counted: T3's writers are fenced by the permit and the
/// server holds transient handles of its own. Its working directory and root still are.
/// Mount namespaces are not translated, so a container with its own view of the folder is not
/// seen. Memory maps are not read.
pub struct ProcFs {
    root: PathBuf,
    own: u32,
}

impl ProcFs {
    pub fn new() -> Self {
        Self::at("/proc", std::process::id())
    }

    /// A process table under `root` (a copy of `/proc`'s layout) in which `own` is the server.
    pub fn at(root: impl Into<PathBuf>, own: u32) -> Self {
        Self {
            root: root.into(),
            own,
        }
    }
}

impl Default for ProcFs {
    fn default() -> Self {
        Self::new()
    }
}

/// `readlink` on a kernel link, as an absolute path of a file that still exists.
fn link_target(link: &Path) -> Option<PathBuf> {
    let target = std::fs::read_link(link).ok()?;
    // Sockets, pipes and anonymous inodes read as `socket:[1]` and the like. A deleted file reads
    // with a suffix and is no longer in the folder.
    (target.is_absolute() && !target.to_string_lossy().ends_with(" (deleted)")).then_some(target)
}

impl ProcessInspector for ProcFs {
    fn find_occupant(&self, folder: &Path) -> io::Result<Option<Occupant>> {
        let mut pids: Vec<u32> = std::fs::read_dir(&self.root)?
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .collect();
        if !pids.contains(&self.own) {
            return Err(io::Error::other(
                "the process table does not list this process",
            ));
        }
        pids.sort_unstable();
        for pid in pids {
            let process = self.root.join(pid.to_string());
            for (hold, name) in [
                (Hold::WorkingDirectory, "cwd"),
                (Hold::Root, "root"),
                (Hold::Executable, "exe"),
            ] {
                if let Some(path) = link_target(&process.join(name))
                    && path.starts_with(folder)
                {
                    return Ok(Some(Occupant { pid, hold, path }));
                }
            }
            if pid == self.own {
                continue;
            }
            let Ok(descriptors) = std::fs::read_dir(process.join("fd")) else {
                continue;
            };
            let mut found: Vec<PathBuf> = descriptors
                .filter_map(|entry| link_target(&entry.ok()?.path()))
                .filter(|path| path.starts_with(folder))
                .collect();
            found.sort_unstable();
            if let Some(path) = found.into_iter().next() {
                return Ok(Some(Occupant {
                    pid,
                    hold: Hold::OpenFile,
                    path,
                }));
            }
        }
        Ok(None)
    }
}

/// Working directory, root and executable of every process the `sysinfo` crate can read.
///
/// This is the best the crate offers on macOS and Windows: it reports how many files a process
/// has open but not which, so a job that writes into the folder without having it as its working
/// directory is not seen there. It also compiles and runs on Linux, where the tests exercise it.
pub struct Sysinfo;

impl ProcessInspector for Sysinfo {
    fn find_occupant(&self, folder: &Path) -> io::Result<Option<Occupant>> {
        use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
        let mut system = System::new();
        system.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing()
                .with_cwd(UpdateKind::Always)
                .with_root(UpdateKind::Always)
                .with_exe(UpdateKind::Always),
        );
        let own = sysinfo::Pid::from_u32(std::process::id());
        if system.process(own).is_none() {
            return Err(io::Error::other(
                "the process table does not list this process",
            ));
        }
        let inside = |path: &Path| {
            path.starts_with(folder)
                || dunce::canonicalize(path).is_ok_and(|real| real.starts_with(folder))
        };
        let mut processes: Vec<_> = system.processes().iter().collect();
        processes.sort_unstable_by_key(|(pid, _)| pid.as_u32());
        for (pid, process) in processes {
            for (hold, path) in [
                (Hold::WorkingDirectory, process.cwd()),
                (Hold::Root, process.root()),
                (Hold::Executable, process.exe()),
            ] {
                if let Some(path) = path.filter(|path| inside(path)) {
                    return Ok(Some(Occupant {
                        pid: pid.as_u32(),
                        hold,
                        path: path.to_owned(),
                    }));
                }
            }
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn link(process: &Path, name: &str, target: &str) {
        std::fs::create_dir_all(process).unwrap();
        let _ = std::fs::remove_file(process.join(name));
        symlink(target, process.join(name)).unwrap();
    }

    struct Table {
        dir: tempfile::TempDir,
    }
    impl Table {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            link(&dir.path().join("1"), "cwd", "/");
            let me = Self { dir };
            me.process(7, "/srv", "/srv");
            me
        }
        fn process(&self, pid: u32, cwd: &str, root: &str) -> PathBuf {
            let process = self.dir.path().join(pid.to_string());
            link(&process, "cwd", cwd);
            link(&process, "root", root);
            link(&process, "exe", "/usr/bin/sh");
            process
        }
        fn open(&self, pid: u32, descriptor: u32, target: &str) {
            let fd = self.dir.path().join(pid.to_string()).join("fd");
            std::fs::create_dir_all(&fd).unwrap();
            symlink(target, fd.join(descriptor.to_string())).unwrap();
        }
        fn scan(&self, folder: &str) -> Option<Occupant> {
            ProcFs::at(self.dir.path(), 7)
                .find_occupant(Path::new(folder))
                .unwrap()
        }
    }

    #[test]
    fn a_working_directory_root_or_executable_inside_the_folder_is_an_occupant() {
        let table = Table::new();
        assert_eq!(table.scan("/work/tree"), None);
        table.process(20, "/work/tree/sub", "/");
        assert_eq!(
            table.scan("/work/tree"),
            Some(Occupant {
                pid: 20,
                hold: Hold::WorkingDirectory,
                path: "/work/tree/sub".into()
            })
        );
        table.process(10, "/", "/work/tree");
        assert_eq!(table.scan("/work/tree").unwrap().hold, Hold::Root);
        let process = table.process(5, "/", "/");
        link(&process, "exe", "/work/tree/bin/server");
        // The lowest pid wins, whatever the directory order.
        assert_eq!(table.scan("/work/tree").unwrap().pid, 5);
        assert_eq!(table.scan("/work/tree").unwrap().hold, Hold::Executable);
    }

    #[test]
    fn a_sibling_with_the_same_prefix_is_not_inside() {
        let table = Table::new();
        table.process(20, "/work/tree-two", "/");
        table.open(20, 4, "/work/tree.log");
        assert_eq!(table.scan("/work/tree"), None);
    }

    #[test]
    fn open_files_count_but_sockets_pipes_and_deleted_files_do_not() {
        let table = Table::new();
        table.process(20, "/", "/");
        table.open(20, 0, "socket:[11]");
        table.open(20, 1, "pipe:[12]");
        table.open(20, 2, "anon_inode:[eventpoll]");
        table.open(20, 3, "/work/tree/build.log (deleted)");
        assert_eq!(table.scan("/work/tree"), None);
        table.open(20, 4, "/work/tree/build.log");
        assert_eq!(
            table.scan("/work/tree"),
            Some(Occupant {
                pid: 20,
                hold: Hold::OpenFile,
                path: "/work/tree/build.log".into()
            })
        );
    }

    #[test]
    fn the_servers_own_descriptors_are_ignored_but_its_working_directory_is_not() {
        let table = Table::new();
        table.open(7, 3, "/work/tree/state.db");
        assert_eq!(table.scan("/work/tree"), None);
        table.process(7, "/work/tree", "/srv");
        assert_eq!(table.scan("/work/tree").unwrap().pid, 7);
    }

    #[test]
    fn processes_that_cannot_be_read_are_skipped_and_an_unreadable_table_fails() {
        let table = Table::new();
        // No cwd, root or fd entries, as for another user's process.
        std::fs::create_dir(table.dir.path().join("30")).unwrap();
        std::fs::write(table.dir.path().join("cpuinfo"), "").unwrap();
        assert_eq!(table.scan("/work/tree"), None);
        let missing = ProcFs::at(table.dir.path().join("absent"), 7);
        assert!(missing.find_occupant(Path::new("/work/tree")).is_err());
        let wrong_self = ProcFs::at(table.dir.path(), 999);
        assert!(wrong_self.find_occupant(Path::new("/work/tree")).is_err());
    }

    #[test]
    fn a_symbolic_link_candidate_resolves_to_the_folder_processes_see() {
        let temp = tempfile::tempdir().unwrap();
        let real = dunce::canonicalize(temp.path()).unwrap().join("real");
        std::fs::create_dir(&real).unwrap();
        let alias = temp.path().join("alias");
        symlink(&real, &alias).unwrap();
        let table = Table::new();
        table.process(20, real.to_str().unwrap(), "/");
        let found = occupant_of(&ProcFs::at(table.dir.path(), 7), &alias).unwrap();
        assert_eq!(found.unwrap().pid, 20);
        let gone = temp.path().join("gone");
        assert_eq!(
            occupant_of(&ProcFs::at(table.dir.path(), 7), &gone).unwrap(),
            None
        );
    }

    #[cfg(unix)]
    mod real {
        use super::*;
        use std::process::{Child, Command, Stdio};

        /// A child whose working directory is `dir` and which stays alive until killed.
        fn sleeper(dir: &Path) -> Child {
            Command::new("sleep")
                .arg("600")
                .current_dir(dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        }

        fn check(inspector: &dyn ProcessInspector) {
            let temp = tempfile::tempdir().unwrap();
            let folder = temp.path().join("tree");
            let alias = temp.path().join("alias");
            std::fs::create_dir_all(folder.join("inner")).unwrap();
            symlink(&folder, &alias).unwrap();
            assert_eq!(occupant_of(inspector, &alias).unwrap(), None);
            let mut child = sleeper(&folder.join("inner"));
            let found = occupant_of(inspector, &alias).unwrap().unwrap();
            assert_eq!(found.pid, child.id());
            assert_eq!(found.hold, Hold::WorkingDirectory);
            child.kill().unwrap();
            child.wait().unwrap();
            assert_eq!(occupant_of(inspector, &alias).unwrap(), None);
        }

        #[test]
        fn the_proc_reader_sees_a_live_child_until_it_is_reaped() {
            check(&ProcFs::new());
        }

        #[test]
        fn the_sysinfo_reader_sees_a_live_child_until_it_is_reaped() {
            check(&Sysinfo);
        }

        #[test]
        fn the_proc_reader_sees_a_file_held_open_by_another_process() {
            let temp = tempfile::tempdir().unwrap();
            let folder = dunce::canonicalize(temp.path()).unwrap();
            let log = folder.join("build.log");
            std::fs::write(&log, "").unwrap();
            let other = tempfile::tempdir().unwrap();
            // `tail -f` holds the file and runs elsewhere, as a detached job's output does.
            let mut child = Command::new("tail")
                .args(["-f", log.to_str().unwrap()])
                .current_dir(other.path())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let found = ProcFs::new().find_occupant(&folder).unwrap().unwrap();
            assert_eq!(
                (found.pid, found.hold, found.path),
                (child.id(), Hold::OpenFile, log)
            );
            child.kill().unwrap();
            child.wait().unwrap();
            assert_eq!(ProcFs::new().find_occupant(&folder).unwrap(), None);
        }
    }
}
