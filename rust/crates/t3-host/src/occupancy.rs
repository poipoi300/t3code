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
    collections::HashSet,
    fmt, io,
    path::{Path, PathBuf},
};

/// How a process holds a path inside the folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hold {
    WorkingDirectory,
    Root,
    Executable,
    OpenFile,
    /// A mount in the process's mount namespace whose source lies inside the folder, such as a
    /// container's bind mount. `path` is the source as this namespace sees it.
    Mount,
    /// An overlay mount in the process's mount namespace has its upper, lower or work folder
    /// inside the folder. `path` is that layer as this namespace sees it.
    Overlay,
    /// The process has more threads and descriptors than a scan reads (see
    /// [`ProcFs::with_thread_descriptor_limit`]), so it cannot be ruled out. `path` is the folder.
    Uninspected,
}

/// `text` with control characters (a newline, an escape code) written out, so that a process
/// name or file name cannot break a line or move a cursor where the text is shown.
pub fn printable(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            if c.is_control() {
                c.escape_debug().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect()
}

/// [`printable`] as a log value: a kernel process name or a path on this machine's own file system
/// (the operator needs it, and the cleanup report shows it too), control characters escaped.
pub fn printed_loggable(text: &str) -> t3_contracts::log_safe::LogText {
    t3_contracts::log_safe::LogText::new(printable(text))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Occupant {
    pub pid: u32,
    /// The process name (`comm`), empty when it could not be read.
    pub name: String,
    pub hold: Hold,
    pub path: PathBuf,
}

impl Occupant {
    /// [`Display`](fmt::Display) as a log value: the process id and name and the path it holds.
    pub fn loggable(&self) -> t3_contracts::log_safe::LogText {
        t3_contracts::log_safe::LogText::new(self.to_string())
    }
}

/// The full detail: for the server's log, not for clients (the process and the paths are the
/// host's). Control characters are escaped.
impl fmt::Display for Occupant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.name.is_empty() {
            write!(f, "pid {}", self.pid)?;
        } else {
            write!(f, "pid {} ({})", self.pid, printable(&self.name))?;
        }
        let path = printable(&self.path.to_string_lossy());
        match self.hold {
            Hold::WorkingDirectory => write!(f, " has its working directory at {path}"),
            Hold::Root => write!(f, " has its root at {path}"),
            Hold::Executable => write!(f, " runs {path}"),
            Hold::OpenFile => write!(f, " has {path} open"),
            Hold::Mount => write!(f, " has {path} mounted"),
            Hold::Overlay => write!(f, " has {path} as a layer of an overlay mount"),
            Hold::Uninspected => write!(f, " has too many threads and descriptors to inspect"),
        }
    }
}

/// A process the scan was not permitted to inspect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    pub pid: u32,
    pub name: String,
}

/// The result of one scan: the occupant, and what the scan could not see.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Scan {
    pub occupant: Option<Occupant>,
    /// Processes that were not permitted to be inspected (other users, root, non-dumpable ones),
    /// up to the occupant when there is one. Skipping them is deliberate: refusing would block
    /// every sweep on a desktop that always has a few.
    pub skipped: usize,
    /// The skipped processes of the server's own user. A "removed" verdict can be audited
    /// against these.
    pub skipped_own_user: Vec<Skipped>,
    /// Distinct mount namespaces whose mounts were read.
    pub namespaces: usize,
    /// A mount point in the scanning process's own mount namespace at or below the folder, the
    /// first by path. Deleting the folder would go through it to what it shows, which is not the
    /// folder's. `None` where the platform's inspector does not read mounts.
    pub mounted_inside: Option<PathBuf>,
}

/// A process table reader. Implementations are blocking and run off the async executor.
pub trait ProcessInspector: Send + Sync {
    /// The lowest-numbered process that holds `folder`, which is canonical, or a path inside it.
    /// Processes that cannot be inspected are skipped. A table that cannot be read at all is an
    /// error: cleanup treats it as "in use".
    fn find_occupant(&self, folder: &Path) -> io::Result<Option<Occupant>>;

    /// [`find_occupant`](Self::find_occupant) with the processes the scan could not see.
    fn scan(&self, folder: &Path) -> io::Result<Scan> {
        Ok(Scan {
            occupant: self.find_occupant(folder)?,
            ..Scan::default()
        })
    }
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
    Ok(scan_of(inspector, path)?.occupant)
}

/// [`occupant_of`] with the scan's bookkeeping.
pub fn scan_of(inspector: &dyn ProcessInspector, path: &Path) -> io::Result<Scan> {
    match dunce::canonicalize(path) {
        Ok(folder) => inspector.scan(&folder),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Scan::default()),
        Err(error) => Err(error),
    }
}

/// Reads `/proc/<pid>/{cwd,root,exe,fd/*}` and the same of every thread with `readlink`, and
/// `/proc/<pid>/mountinfo` once per mount namespace.
///
/// The server's own descriptors are not counted: T3's writers are fenced by the permit and the
/// server holds transient handles of its own. Its working directory and root still are.
///
/// A mount namespace shows paths as it sees them, so a container that binds the folder at `/app`
/// does not read as the folder. Its mounts do: a mount whose source lies inside the folder makes
/// every process of that namespace an occupant, whether or not the scan may read its files.
/// A mount of a folder above the candidate is not an occupant by itself (a sandbox with the whole
/// home directory mounted would block every sweep), and a container that is not a distinct
/// namespace is seen through its paths. Memory maps are not read.
pub struct ProcFs {
    root: PathBuf,
    own: u32,
    thread_descriptors: usize,
}

/// How many descriptor links of a process's threads a scan reads, when the process's main thread
/// has exited and its threads' tables have to be read one by one. Threads share one table, so
/// that costs `threads x descriptors` for the same answer: a process with 1000 threads of 1000
/// descriptors took over a second, and one with 4000 of 8000 over 40 s. Past the limit the process
/// counts as an occupant.
pub const THREAD_DESCRIPTORS: usize = 262_144;

impl ProcFs {
    pub fn new() -> Self {
        Self::at("/proc", std::process::id())
    }

    /// A process table under `root` (a copy of `/proc`'s layout) in which `own` is the server.
    pub fn at(root: impl Into<PathBuf>, own: u32) -> Self {
        Self {
            root: root.into(),
            own,
            thread_descriptors: THREAD_DESCRIPTORS,
        }
    }

    /// Reads at most `limit` descriptor links per process through its threads (the default is
    /// [`THREAD_DESCRIPTORS`]).
    pub fn with_thread_descriptor_limit(mut self, limit: usize) -> Self {
        self.thread_descriptors = limit;
        self
    }

    fn comm(&self, pid: u32) -> String {
        std::fs::read_to_string(self.root.join(pid.to_string()).join("comm"))
            .map(|name| name.trim().to_owned())
            .unwrap_or_default()
    }

    fn uid(&self, pid: u32) -> Option<String> {
        let status =
            std::fs::read_to_string(self.root.join(pid.to_string()).join("status")).ok()?;
        let line = status.lines().find_map(|line| line.strip_prefix("Uid:"))?;
        line.split_whitespace().next().map(str::to_owned)
    }
}

impl Default for ProcFs {
    fn default() -> Self {
        Self::new()
    }
}

/// What reading one process showed: whether anything could be read, and whether the kernel
/// refused something.
#[derive(Default)]
struct Access {
    readable: bool,
    denied: bool,
}

impl Access {
    fn note<T>(&mut self, result: &io::Result<T>) {
        match result {
            Ok(_) => self.readable = true,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => self.denied = true,
            Err(_) => {}
        }
    }

    fn unreadable(&self) -> bool {
        self.denied && !self.readable
    }
}

const DELETED: &str = " (deleted)";

/// Whether a link whose text ends in the kernel's suffix names a path that is gone. A path that
/// cannot be read (a folder without search permission, say) is not known to be gone, so the link
/// counts as live: only "not found", or a different file under that name, rules a link out.
#[cfg(unix)]
fn names_a_gone_path(link: &Path, text: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let gone = |error: &io::Error| error.kind() == io::ErrorKind::NotFound;
    match (std::fs::metadata(link), std::fs::metadata(text)) {
        (Ok(link), Ok(text)) => (link.dev(), link.ino()) != (text.dev(), text.ino()),
        (_, Err(error)) | (Err(error), _) => gone(&error),
    }
}

#[cfg(not(unix))]
fn names_a_gone_path(_: &Path, _: &Path) -> bool {
    true
}

/// `readlink` on a kernel link, as an absolute path of a file that still exists.
fn link_target(link: &Path, access: &mut Access) -> Option<PathBuf> {
    let target = std::fs::read_link(link);
    access.note(&target);
    let target = target.ok()?;
    // Sockets, pipes and anonymous inodes read as `socket:[1]` and the like.
    if !target.is_absolute() {
        return None;
    }
    // The kernel appends the suffix to the path of an unlinked file, which is no longer in the
    // folder. A live file can end in it too: following the link reaches that very file.
    if target.to_string_lossy().ends_with(DELETED) && names_a_gone_path(link, &target) {
        return None;
    }
    Some(target)
}

/// What reading one `fd` folder showed.
#[derive(Default)]
struct Descriptors {
    /// Whether any descriptor is open.
    any: bool,
    /// The first open file inside the folder.
    found: Option<PathBuf>,
    /// The budget ran out before every descriptor was read.
    exhausted: bool,
}

/// The first open file inside `folder` among the descriptors in `fd`. At most `budget`
/// descriptors are read, and the budget is spent as they are.
fn open_file_inside(
    fd: &Path,
    folder: &Path,
    access: &mut Access,
    budget: &mut usize,
) -> Descriptors {
    let descriptors = std::fs::read_dir(fd);
    access.note(&descriptors);
    let Ok(descriptors) = descriptors else {
        return Descriptors::default();
    };
    let mut read = Descriptors::default();
    let mut found = Vec::new();
    for entry in descriptors {
        read.any = true;
        if *budget == 0 {
            read.exhausted = true;
            break;
        }
        *budget -= 1;
        if let Some(path) = entry
            .ok()
            .and_then(|entry| link_target(&entry.path(), access))
            .filter(|path| path.starts_with(folder))
        {
            found.push(path);
        }
    }
    found.sort_unstable();
    read.found = found.into_iter().next();
    read
}

/// One row of `/proc/<pid>/mountinfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Mount {
    dev: String,
    /// The mounted directory's path inside its filesystem.
    root: String,
    mount_point: String,
    fs_type: String,
    /// The filesystem's own options (the last field), still escaped.
    super_options: String,
}

fn unescape(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let octal = (bytes[at] == b'\\')
            .then(|| bytes.get(at + 1..at + 4))
            .flatten()
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        match octal {
            Some(byte) => {
                out.push(byte);
                at += 4;
            }
            None => {
                out.push(bytes[at]);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_mountinfo(text: &str) -> Vec<Mount> {
    text.lines()
        .filter_map(|line| {
            let fields: Vec<&str> = line.split_whitespace().collect();
            // `id parent major:minor root mount-point options [optional fields] - type source
            // super-options`.
            let separator = fields.iter().skip(6).position(|field| *field == "-")? + 6;
            Some(Mount {
                dev: (*fields.get(2)?).to_owned(),
                root: unescape(fields.get(3)?),
                mount_point: unescape(fields.get(4)?),
                fs_type: (*fields.get(separator + 1)?).to_owned(),
                super_options: fields.get(separator + 3).copied().unwrap_or("").to_owned(),
            })
        })
        .collect()
}

impl Mount {
    /// The folders an overlay mount is built from and written to (`lowerdir`, `upperdir`,
    /// `workdir`), as the namespace that mounted it saw them.
    fn overlay_folders(&self) -> Vec<String> {
        if self.fs_type != "overlay" {
            return Vec::new();
        }
        self.super_options
            .split(',')
            .filter_map(|option| option.split_once('='))
            .flat_map(|(key, value)| match key {
                "lowerdir" => unescape(value)
                    .split(':')
                    .map(str::to_owned)
                    .collect::<Vec<_>>(),
                "upperdir" | "workdir" => vec![unescape(value)],
                _ => Vec::new(),
            })
            .collect()
    }
}

/// What follows `base` in `path`, when `path` is `base` or inside it.
fn relative<'a>(path: &'a str, base: &str) -> Option<&'a str> {
    if base == "/" {
        return path.strip_prefix('/');
    }
    let rest = path.strip_prefix(base)?;
    if rest.is_empty() {
        Some("")
    } else {
        rest.strip_prefix('/')
    }
}

fn join(base: &str, rest: &str) -> String {
    match (rest.is_empty(), base.ends_with('/')) {
        (true, _) => base.to_owned(),
        (false, true) => format!("{base}{rest}"),
        (false, false) => format!("{base}/{rest}"),
    }
}

/// The folder as filesystems see it: the device and the path inside it. A bind mount of the
/// folder, or of anything inside it, in any namespace carries that device and a path below it.
struct Target {
    folder: String,
    cover: Mount,
    /// The folder's path inside `cover`'s filesystem.
    root: String,
}

impl Target {
    fn new(own_mounts: &[Mount], folder: &Path) -> Option<Self> {
        let folder = folder.to_string_lossy().into_owned();
        // A later row of the same mount point is mounted over the earlier one.
        let (cover, inner) = own_mounts
            .iter()
            .enumerate()
            .filter_map(|(index, mount)| {
                Some((mount, relative(&folder, &mount.mount_point)?, index))
            })
            .max_by_key(|(mount, _, index)| (mount.mount_point.len(), *index))
            .map(|(mount, inner, _)| (mount.clone(), inner.to_owned()))?;
        let root = join(&cover.root, &inner);
        Some(Self {
            folder,
            cover,
            root,
        })
    }

    /// The first mount of `mounts` whose source lies inside the folder, as a path in the folder.
    fn source_inside(&self, mounts: &[Mount]) -> Option<PathBuf> {
        mounts.iter().find_map(|mount| {
            // The mount that carries the folder itself is the view every namespace inherits.
            if *mount == self.cover || mount.dev != self.cover.dev {
                return None;
            }
            let inside = relative(&mount.root, &self.root)?;
            Some(join(&self.folder, inside).into())
        })
    }

    /// The first overlay folder (lower, upper or work) of `mounts` at or inside the folder. An
    /// overlay shows its own device and root, so its layers are only named in its options, in
    /// the paths of the namespace that mounted it.
    fn overlay_layer_inside(&self, mounts: &[Mount]) -> Option<PathBuf> {
        mounts
            .iter()
            .flat_map(Mount::overlay_folders)
            .filter(|layer| relative(layer, &self.folder).is_some())
            .min()
            .map(PathBuf::from)
    }

    /// The first mount point of `mounts` at or below the folder, by path.
    fn mount_point_inside(&self, mounts: &[Mount]) -> Option<PathBuf> {
        mounts
            .iter()
            .filter(|mount| relative(&mount.mount_point, &self.folder).is_some())
            .map(|mount| &mount.mount_point)
            .min()
            .map(PathBuf::from)
    }
}

/// The mount namespaces already read. `ns/mnt` is a link of the same inode for every process of
/// a namespace, but a process the scan may not ptrace hides it, so those are told apart by the
/// text of their mounts.
///
/// `mountinfo` lists what the reader's root can reach, so processes of one namespace with
/// different roots (a `chroot`, a container's root) read differently: a link is only the same
/// view together with the same root.
#[derive(Default)]
struct Namespaces {
    by_link: HashSet<(String, Root)>,
    by_text: HashSet<Vec<u8>>,
}

/// A process's root directory: the path its link shows and, where the platform can say, the
/// directory itself.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct Root {
    link: String,
    id: Option<(u64, u64)>,
}

impl Namespaces {
    fn count(&self) -> usize {
        self.by_link.len() + self.by_text.len()
    }
}

#[cfg(unix)]
fn directory_id(path: &Path) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

#[cfg(not(unix))]
fn directory_id(_: &Path) -> Option<(u64, u64)> {
    None
}

impl ProcFs {
    fn mounts_inside(
        &self,
        pid: u32,
        target: &Target,
        seen: &mut Namespaces,
    ) -> Option<(Hold, PathBuf)> {
        let process = self.root.join(pid.to_string());
        let link = std::fs::read_link(process.join("ns").join("mnt")).ok();
        let root = std::fs::read_link(process.join("root")).ok();
        // Without both links the namespace and the root are not known, and the text of the
        // mounts tells the views apart.
        let key = link.zip(root).map(|(link, root)| {
            (
                link.to_string_lossy().into_owned(),
                Root {
                    link: root.to_string_lossy().into_owned(),
                    id: directory_id(&process.join("root")),
                },
            )
        });
        if let Some(key) = &key
            && seen.by_link.contains(key)
        {
            return None;
        }
        let text = std::fs::read(process.join("mountinfo")).ok()?;
        match key {
            Some(key) => {
                seen.by_link.insert(key);
            }
            None => {
                if seen.by_text.contains(&text) {
                    return None;
                }
                seen.by_text.insert(text.clone());
            }
        }
        let mounts = parse_mountinfo(&String::from_utf8_lossy(&text));
        target
            .source_inside(&mounts)
            .map(|path| (Hold::Mount, path))
            .or_else(|| {
                target
                    .overlay_layer_inside(&mounts)
                    .map(|path| (Hold::Overlay, path))
            })
    }

    /// The process's own links, its threads' and, when the process holds no descriptors itself
    /// (a main thread that exited), its threads' descriptors.
    fn holds(&self, pid: u32, folder: &Path, access: &mut Access) -> Option<(Hold, PathBuf)> {
        let process = self.root.join(pid.to_string());
        for (hold, name) in [
            (Hold::WorkingDirectory, "cwd"),
            (Hold::Root, "root"),
            (Hold::Executable, "exe"),
        ] {
            if let Some(path) = link_target(&process.join(name), access)
                && path.starts_with(folder)
            {
                return Some((hold, path));
            }
        }
        // A thread can have a working directory of its own (`unshare(CLONE_FS)`), and the main
        // thread can be gone while the others run.
        let mut tasks: Vec<u32> = std::fs::read_dir(process.join("task"))
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .filter(|task| *task != pid)
            .collect();
        tasks.sort_unstable();
        for task in &tasks {
            let task = process.join("task").join(task.to_string());
            for (hold, name) in [(Hold::WorkingDirectory, "cwd"), (Hold::Root, "root")] {
                if let Some(path) = link_target(&task.join(name), access)
                    && path.starts_with(folder)
                {
                    return Some((hold, path));
                }
            }
        }
        if pid == self.own {
            return None;
        }
        let mut unlimited = usize::MAX;
        let leader = open_file_inside(&process.join("fd"), folder, access, &mut unlimited);
        if let Some(path) = leader.found {
            return Some((Hold::OpenFile, path));
        }
        if !leader.any {
            let mut budget = self.thread_descriptors;
            for task in &tasks {
                let fd = process.join("task").join(task.to_string()).join("fd");
                let read = open_file_inside(&fd, folder, access, &mut budget);
                if let Some(path) = read.found {
                    return Some((Hold::OpenFile, path));
                }
                if read.exhausted {
                    return Some((Hold::Uninspected, folder.to_owned()));
                }
            }
        }
        None
    }
}

impl ProcessInspector for ProcFs {
    fn find_occupant(&self, folder: &Path) -> io::Result<Option<Occupant>> {
        Ok(self.scan(folder)?.occupant)
    }

    fn scan(&self, folder: &Path) -> io::Result<Scan> {
        let mut pids: Vec<u32> = std::fs::read_dir(&self.root)?
            .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
            .collect();
        if !pids.contains(&self.own) {
            return Err(io::Error::other(
                "the process table does not list this process",
            ));
        }
        pids.sort_unstable();
        let own_mounts = std::fs::read(self.root.join(self.own.to_string()).join("mountinfo"))?;
        let own_mounts = parse_mountinfo(&String::from_utf8_lossy(&own_mounts));
        let target = Target::new(&own_mounts, folder)
            .ok_or_else(|| io::Error::other("no mount of this process covers the folder"))?;
        let own_uid = self.uid(self.own);
        let mut scan = Scan {
            mounted_inside: target.mount_point_inside(&own_mounts),
            ..Scan::default()
        };
        let mut namespaces = Namespaces::default();
        for pid in pids {
            let mut access = Access::default();
            let found = self
                .holds(pid, folder, &mut access)
                .or_else(|| self.mounts_inside(pid, &target, &mut namespaces));
            if let Some((hold, path)) = found {
                scan.occupant = Some(Occupant {
                    pid,
                    name: self.comm(pid),
                    hold,
                    path,
                });
                break;
            }
            if access.unreadable() {
                scan.skipped += 1;
                if own_uid.is_some() && self.uid(pid) == own_uid {
                    scan.skipped_own_user.push(Skipped {
                        pid,
                        name: self.comm(pid),
                    });
                }
            }
        }
        scan.namespaces = namespaces.count();
        Ok(scan)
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
                        name: process.name().to_string_lossy().into_owned(),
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

    const ROOT_MOUNT: &str = "22 1 8:1 / / rw,relatime - ext4 /dev/sda1 rw\n";

    struct Table {
        dir: tempfile::TempDir,
    }
    impl Table {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            link(&dir.path().join("1"), "cwd", "/");
            let me = Self { dir };
            me.process(7, "/srv", "/srv");
            me.mountinfo(7, ROOT_MOUNT);
            me
        }
        fn mountinfo(&self, pid: u32, text: &str) {
            let process = self.dir.path().join(pid.to_string());
            std::fs::create_dir_all(&process).unwrap();
            std::fs::write(process.join("mountinfo"), text).unwrap();
        }
        fn namespace(&self, pid: u32, inode: &str) {
            let process = self.dir.path().join(pid.to_string()).join("ns");
            std::fs::create_dir_all(&process).unwrap();
            symlink(format!("mnt:[{inode}]"), process.join("mnt")).unwrap();
        }
        fn comm(&self, pid: u32, name: &str) {
            let process = self.dir.path().join(pid.to_string());
            std::fs::create_dir_all(&process).unwrap();
            std::fs::write(process.join("comm"), format!("{name}\n")).unwrap();
        }
        fn thread(&self, pid: u32, tid: u32, cwd: &str) -> PathBuf {
            let task = self
                .dir
                .path()
                .join(pid.to_string())
                .join("task")
                .join(tid.to_string());
            link(&task, "cwd", cwd);
            link(&task, "root", "/");
            task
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
                name: String::new(),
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
                name: String::new(),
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

    fn mount_row(dev: &str, root: &str, mount_point: &str) -> String {
        format!("580 571 {dev} {root} {mount_point} rw,relatime - ext4 /dev/sda1 rw\n")
    }

    /// A process that may be listed but not read, with these mounts, as a root container is.
    fn container(table: &Table, pid: u32, own_view: &str, mounts: &str) {
        std::fs::create_dir_all(table.dir.path().join(pid.to_string())).unwrap();
        table.mountinfo(pid, &format!("{own_view}{mounts}"));
    }

    #[test]
    fn a_mount_whose_source_lies_inside_the_folder_is_an_occupant() {
        let table = Table::new();
        container(
            &table,
            30,
            ROOT_MOUNT,
            &mount_row("8:1", "/work/tree", "/app"),
        );
        table.comm(30, "postgres");
        assert_eq!(
            table.scan("/work/tree"),
            Some(Occupant {
                pid: 30,
                name: "postgres".into(),
                hold: Hold::Mount,
                path: "/work/tree".into()
            })
        );
        // A mount of a subfolder is inside as well, and reports the folder it mounts.
        let table = Table::new();
        container(
            &table,
            30,
            ROOT_MOUNT,
            &mount_row("8:1", "/work/tree/data", "/var/lib"),
        );
        assert_eq!(
            table.scan("/work/tree").unwrap().path,
            Path::new("/work/tree/data")
        );
    }

    #[test]
    fn a_mount_of_another_folder_device_or_an_ancestor_is_not_an_occupant() {
        for (dev, root) in [
            ("8:1", "/work/tree-two"),
            ("8:1", "/work/tree.log"),
            ("8:1", "/work"),
            ("8:1", "/"),
            ("8:2", "/work/tree"),
        ] {
            let table = Table::new();
            container(&table, 30, ROOT_MOUNT, &mount_row(dev, root, "/app"));
            assert_eq!(table.scan("/work/tree"), None, "{dev} {root}");
        }
    }

    #[test]
    fn mount_sources_are_mapped_through_the_filesystem_the_folder_is_on() {
        let own = format!("{ROOT_MOUNT}{}", mount_row("8:2", "/@home", "/home"));
        let table = Table::new();
        table.mountinfo(7, &own);
        // The view every process inherits is not an occupant, a bind of the folder is.
        container(&table, 20, &own, "");
        assert_eq!(table.scan("/home/me/tree"), None);
        container(
            &table,
            21,
            &own,
            &mount_row("8:2", "/@home/me/tree/data", "/data"),
        );
        let found = table.scan("/home/me/tree").unwrap();
        assert_eq!((found.pid, found.path), (21, "/home/me/tree/data".into()));
        // The folder as the root filesystem sees it is not the folder on the home filesystem.
        let table = Table::new();
        table.mountinfo(7, &own);
        container(&table, 22, &own, &mount_row("8:1", "/home/me/tree", "/app"));
        assert_eq!(table.scan("/home/me/tree"), None);
    }

    #[test]
    fn a_folder_that_is_a_mount_point_is_not_its_own_occupant_but_a_second_mount_is() {
        let own = format!("{ROOT_MOUNT}{}", mount_row("8:3", "/", "/work/tree"));
        let table = Table::new();
        table.mountinfo(7, &own);
        container(&table, 20, &own, "");
        assert_eq!(table.scan("/work/tree"), None);
        container(&table, 21, &own, &mount_row("8:3", "/", "/srv/elsewhere"));
        assert_eq!(table.scan("/work/tree").unwrap().pid, 21);
    }

    #[test]
    fn a_bind_mount_in_the_servers_own_namespace_is_an_occupant() {
        let table = Table::new();
        table.mountinfo(
            7,
            &format!(
                "{ROOT_MOUNT}{}",
                mount_row("8:1", "/work/tree", "/mnt/alias")
            ),
        );
        let found = table.scan("/work/tree").unwrap();
        assert_eq!((found.pid, found.hold), (7, Hold::Mount));
    }

    #[test]
    fn mount_points_and_sources_with_escaped_characters_are_decoded() {
        let table = Table::new();
        container(
            &table,
            30,
            ROOT_MOUNT,
            &mount_row("8:1", "/work/my\\040tree", "/app"),
        );
        assert_eq!(
            table.scan("/work/my tree").unwrap().path,
            Path::new("/work/my tree")
        );
    }

    #[test]
    fn mounts_are_read_once_per_mount_namespace() {
        let table = Table::new();
        table.namespace(7, "100");
        let hit = format!("{ROOT_MOUNT}{}", mount_row("8:1", "/work/tree", "/app"));
        for (pid, inode) in [(20, "200"), (21, "200"), (22, "300")] {
            table.process(pid, "/", "/");
            table.namespace(pid, inode);
            table.mountinfo(pid, ROOT_MOUNT);
        }
        let scan = ProcFs::at(table.dir.path(), 7)
            .scan(Path::new("/work/tree"))
            .unwrap();
        assert_eq!((scan.occupant, scan.namespaces), (None, 3));
        // Process 21 shares process 20's namespace, so its mounts are not read again.
        table.mountinfo(21, &hit);
        let scan = ProcFs::at(table.dir.path(), 7)
            .scan(Path::new("/work/tree"))
            .unwrap();
        assert_eq!((scan.occupant, scan.namespaces), (None, 3));
        table.mountinfo(22, &hit);
        let scan = ProcFs::at(table.dir.path(), 7)
            .scan(Path::new("/work/tree"))
            .unwrap();
        assert_eq!(scan.occupant.unwrap().pid, 22);
    }

    #[test]
    fn a_namespace_that_hides_its_link_is_told_apart_by_its_mounts() {
        let table = Table::new();
        for pid in [20, 21, 22] {
            table.mountinfo(pid, ROOT_MOUNT);
        }
        table.mountinfo(22, &format!("{ROOT_MOUNT}{}", mount_row("8:1", "/x", "/y")));
        let scan = ProcFs::at(table.dir.path(), 7)
            .scan(Path::new("/work/tree"))
            .unwrap();
        // The server and 20, 21 read alike, 22 differs.
        assert_eq!(scan.namespaces, 2);
    }

    #[test]
    fn a_table_that_does_not_show_the_servers_mounts_fails() {
        let table = Table::new();
        std::fs::remove_file(table.dir.path().join("7").join("mountinfo")).unwrap();
        assert!(
            ProcFs::at(table.dir.path(), 7)
                .scan(Path::new("/work/tree"))
                .is_err()
        );
        table.mountinfo(7, "");
        assert!(
            ProcFs::at(table.dir.path(), 7)
                .scan(Path::new("/work/tree"))
                .is_err()
        );
    }

    #[test]
    fn a_thread_of_a_process_whose_main_thread_exited_is_an_occupant() {
        let table = Table::new();
        // The leader is a zombie: it has no working directory, root or descriptors.
        std::fs::create_dir_all(table.dir.path().join("20")).unwrap();
        table.thread(20, 21, "/work/tree/sub");
        assert_eq!(
            table.scan("/work/tree"),
            Some(Occupant {
                pid: 20,
                name: String::new(),
                hold: Hold::WorkingDirectory,
                path: "/work/tree/sub".into()
            })
        );
        let table = Table::new();
        table.process(20, "/", "/");
        table.thread(20, 21, "/work/tree-two");
        assert_eq!(table.scan("/work/tree"), None);
    }

    #[test]
    fn a_thread_with_its_own_root_is_an_occupant() {
        let table = Table::new();
        table.process(20, "/", "/");
        let task = table.thread(20, 21, "/");
        link(&task, "root", "/work/tree");
        assert_eq!(table.scan("/work/tree").unwrap().hold, Hold::Root);
    }

    #[test]
    fn descriptors_are_read_per_thread_only_when_the_main_thread_has_none() {
        let table = Table::new();
        std::fs::create_dir_all(table.dir.path().join("20").join("fd")).unwrap();
        let task = table.thread(20, 21, "/");
        std::fs::create_dir_all(task.join("fd")).unwrap();
        symlink("/work/tree/log", task.join("fd").join("3")).unwrap();
        let found = table.scan("/work/tree").unwrap();
        assert_eq!((found.pid, found.hold), (20, Hold::OpenFile));
        // With descriptors of its own the leader's table is the threads' table.
        table.open(20, 0, "socket:[1]");
        assert_eq!(table.scan("/work/tree"), None);
    }

    #[test]
    fn a_live_file_or_folder_named_with_the_deleted_suffix_still_counts() {
        let temp = tempfile::tempdir().unwrap();
        let folder = dunce::canonicalize(temp.path()).unwrap();
        let file = folder.join("out (deleted)");
        std::fs::write(&file, "").unwrap();
        let sub = folder.join("sub (deleted)");
        std::fs::create_dir(&sub).unwrap();
        let table = Table::new();
        table.process(20, "/", "/");
        table.open(20, 3, file.to_str().unwrap());
        let found = ProcFs::at(table.dir.path(), 7).scan(&folder).unwrap();
        assert_eq!(
            found.occupant,
            Some(Occupant {
                pid: 20,
                name: String::new(),
                hold: Hold::OpenFile,
                path: file
            })
        );
        let table = Table::new();
        table.process(20, sub.to_str().unwrap(), "/");
        let found = ProcFs::at(table.dir.path(), 7).scan(&folder).unwrap();
        assert_eq!(found.occupant.unwrap().hold, Hold::WorkingDirectory);
        // The kernel's own marker names a path that is gone.
        let table = Table::new();
        table.process(20, "/", "/");
        table.open(20, 3, folder.join("gone (deleted)").to_str().unwrap());
        assert_eq!(
            ProcFs::at(table.dir.path(), 7)
                .scan(&folder)
                .unwrap()
                .occupant,
            None
        );
    }

    #[test]
    fn processes_the_scan_may_not_read_are_counted_not_refused() {
        let table = Table::new();
        let hidden = table.dir.path().join("40");
        table.process(40, "/work/tree", "/");
        std::fs::set_permissions(&hidden, std::os::unix::fs::PermissionsExt::from_mode(0o000))
            .unwrap();
        let readable = std::fs::read_dir(&hidden).is_ok();
        let scan = ProcFs::at(table.dir.path(), 7)
            .scan(Path::new("/work/tree"))
            .unwrap();
        std::fs::set_permissions(&hidden, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        if readable {
            // Running as root: nothing is unreadable.
            return;
        }
        assert_eq!((scan.occupant, scan.skipped), (None, 1));
        // A process with nothing in its directory has simply gone.
        std::fs::create_dir(table.dir.path().join("41")).unwrap();
        let scan = ProcFs::at(table.dir.path(), 7)
            .scan(Path::new("/work/tree"))
            .unwrap();
        assert_eq!(scan.skipped, 0);
    }

    #[test]
    fn a_mount_point_at_or_inside_the_folder_is_reported_and_others_are_not() {
        let scan = |extra: &str| {
            let table = Table::new();
            table.mountinfo(7, &format!("{ROOT_MOUNT}{extra}"));
            ProcFs::at(table.dir.path(), 7)
                .scan(Path::new("/work/tree"))
                .unwrap()
        };
        for (mount_point, expected) in [
            ("/work/tree/data", Some("/work/tree/data")),
            ("/work/tree/a/b", Some("/work/tree/a/b")),
            ("/work/tree/my\\040data", Some("/work/tree/my data")),
            // The checkout itself: its files are another filesystem's.
            ("/work/tree", Some("/work/tree")),
            ("/work/tree-two", None),
            ("/work/tree.log", None),
            ("/work", None),
            ("/srv/data", None),
        ] {
            let found = scan(&mount_row("0:50", "/", mount_point));
            assert_eq!(
                found.mounted_inside.as_deref(),
                expected.map(Path::new),
                "{mount_point}"
            );
        }
        // The first by path, whatever the table's order.
        let found = scan(&format!(
            "{}{}",
            mount_row("0:50", "/", "/work/tree/z"),
            mount_row("0:51", "/", "/work/tree/a")
        ));
        assert_eq!(
            found.mounted_inside.as_deref(),
            Some(Path::new("/work/tree/a"))
        );
        // A mount inside the folder is not a process that holds it.
        assert_eq!(found.occupant, None);
    }

    fn overlay_row(options: &str) -> String {
        format!("590 571 0:60 / /merged rw,relatime - overlay overlay rw,{options}\n")
    }

    #[test]
    fn an_overlay_with_a_layer_inside_the_folder_is_an_occupant() {
        for (options, layer) in [
            (
                "lowerdir=/ro,upperdir=/work/tree/up,workdir=/srv/w",
                "/work/tree/up",
            ),
            (
                "lowerdir=/ro,upperdir=/srv/up,workdir=/work/tree/w",
                "/work/tree/w",
            ),
            (
                "lowerdir=/a:/work/tree/lower:/b,upperdir=/srv/up,workdir=/srv/w",
                "/work/tree/lower",
            ),
            (
                "lowerdir=/ro,upperdir=/work/tree/my\\040up,workdir=/srv/w",
                "/work/tree/my up",
            ),
        ] {
            let table = Table::new();
            container(&table, 30, ROOT_MOUNT, &overlay_row(options));
            let found = table
                .scan("/work/tree")
                .unwrap_or_else(|| panic!("{options}"));
            assert_eq!(
                (found.pid, found.hold, found.path),
                (30, Hold::Overlay, layer.into()),
                "{options}"
            );
            // The server's own namespace as well.
            let table = Table::new();
            table.mountinfo(7, &format!("{ROOT_MOUNT}{}", overlay_row(options)));
            assert_eq!(table.scan("/work/tree").unwrap().hold, Hold::Overlay);
        }
        for options in [
            "lowerdir=/ro,upperdir=/srv/up,workdir=/srv/w",
            "lowerdir=/work/tree-two:/work,upperdir=/work/tree.up,workdir=/srv/w",
        ] {
            let table = Table::new();
            container(&table, 30, ROOT_MOUNT, &overlay_row(options));
            assert_eq!(table.scan("/work/tree"), None, "{options}");
        }
        // Only an overlay's options name layers.
        let table = Table::new();
        let row = overlay_row("lowerdir=/ro,upperdir=/work/tree/up").replace("overlay", "tmpfs");
        container(&table, 30, ROOT_MOUNT, &row);
        assert_eq!(table.scan("/work/tree"), None);
    }

    #[test]
    fn a_process_with_another_root_does_not_hide_the_mounts_of_its_namespace() {
        let table = Table::new();
        table.process(7, "/srv", "/");
        table.namespace(7, "100");
        // Same namespace, different roots: the first (lowest pid) is chrooted and shows nothing.
        table.process(20, "/", "/jail");
        table.process(21, "/", "/");
        for pid in [20, 21] {
            table.namespace(pid, "200");
        }
        table.mountinfo(20, ROOT_MOUNT);
        let hit = format!("{ROOT_MOUNT}{}", mount_row("8:1", "/work/tree", "/app"));
        table.mountinfo(21, &hit);
        let found = table.scan("/work/tree").unwrap();
        assert_eq!((found.pid, found.hold), (21, Hold::Mount));
        // The same root in the same namespace is read once.
        table.process(22, "/", "/");
        table.namespace(22, "200");
        table.mountinfo(22, ROOT_MOUNT);
        table.mountinfo(21, ROOT_MOUNT);
        let scan = ProcFs::at(table.dir.path(), 7)
            .scan(Path::new("/work/tree"))
            .unwrap();
        assert_eq!((scan.occupant, scan.namespaces), (None, 3));
    }

    #[test]
    fn a_deleted_suffix_on_a_path_that_cannot_be_read_counts_as_live() {
        let temp = tempfile::tempdir().unwrap();
        let folder = dunce::canonicalize(temp.path()).unwrap();
        let locked = folder.join("locked");
        std::fs::create_dir(&locked).unwrap();
        let file = locked.join("f (deleted)");
        std::fs::write(&file, "").unwrap();
        std::fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o000))
            .unwrap();
        let readable = std::fs::metadata(&file).is_ok();
        let table = Table::new();
        table.process(20, "/", "/");
        table.open(20, 3, file.to_str().unwrap());
        let found = ProcFs::at(table.dir.path(), 7).scan(&folder).unwrap();
        // The same, with the working directory.
        let table = Table::new();
        table.process(20, locked.join("d (deleted)").to_str().unwrap(), "/");
        let in_directory = ProcFs::at(table.dir.path(), 7).scan(&folder).unwrap();
        std::fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o755))
            .unwrap();
        if readable {
            // Running as root: nothing is unreadable.
            return;
        }
        assert_eq!(
            found.occupant.map(|o| (o.pid, o.hold)),
            Some((20, Hold::OpenFile))
        );
        assert_eq!(
            in_directory.occupant.map(|o| (o.pid, o.hold)),
            Some((20, Hold::WorkingDirectory))
        );
    }

    #[test]
    fn threads_are_read_up_to_a_limit_and_a_process_past_it_is_an_occupant() {
        let table = Table::new();
        // A zombie leader, so every thread's descriptors are read.
        std::fs::create_dir_all(table.dir.path().join("20")).unwrap();
        for tid in [21, 22, 23] {
            let task = table.thread(20, tid, "/");
            std::fs::create_dir_all(task.join("fd")).unwrap();
            for descriptor in 0..4 {
                symlink(
                    format!("socket:[{descriptor}]"),
                    task.join("fd").join(descriptor.to_string()),
                )
                .unwrap();
            }
        }
        let scan = |limit| {
            ProcFs::at(table.dir.path(), 7)
                .with_thread_descriptor_limit(limit)
                .scan(Path::new("/work/tree"))
                .unwrap()
        };
        assert_eq!(scan(12).occupant, None);
        let past = scan(11).occupant.unwrap();
        assert_eq!(
            (past.pid, past.hold, past.path),
            (20, Hold::Uninspected, "/work/tree".into())
        );
        // A file inside the folder within the budget is named as such.
        let task = table.dir.path().join("20/task/21/fd");
        symlink("/work/tree/log", task.join("9")).unwrap();
        let found = scan(100).occupant.unwrap();
        assert_eq!(
            (found.hold, found.path),
            (Hold::OpenFile, "/work/tree/log".into())
        );
        // The default limit is generous.
        let scan = ProcFs::at(table.dir.path(), 7)
            .scan(Path::new("/work/tree"))
            .unwrap();
        assert_eq!(scan.occupant.unwrap().hold, Hold::OpenFile);
    }

    #[test]
    fn control_characters_in_a_name_or_path_are_written_out() {
        let occupant = Occupant {
            pid: 1,
            name: "a\nFAKE\u{1b}[31m".into(),
            hold: Hold::OpenFile,
            path: "/w/t/x\nINJECTED\u{1b}[2J".into(),
        };
        let text = occupant.to_string();
        assert!(!text.chars().any(char::is_control), "{text:?}");
        assert_eq!(
            text,
            "pid 1 (a\\nFAKE\\u{1b}[31m) has /w/t/x\\nINJECTED\\u{1b}[2J open"
        );
        assert_eq!(printable("tab\there"), "tab\\there");
        assert_eq!(printable("plain ünïcode"), "plain ünïcode");
    }

    #[test]
    fn an_occupant_reads_as_a_sentence() {
        let occupant = |name: &str, hold| Occupant {
            pid: 4242,
            name: name.into(),
            hold,
            path: "/w/t/x".into(),
        };
        assert_eq!(
            occupant("node", Hold::WorkingDirectory).to_string(),
            "pid 4242 (node) has its working directory at /w/t/x"
        );
        assert_eq!(
            occupant("", Hold::OpenFile).to_string(),
            "pid 4242 has /w/t/x open"
        );
        assert_eq!(
            occupant("dockerd", Hold::Mount).to_string(),
            "pid 4242 (dockerd) has /w/t/x mounted"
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

        fn spawn_ready(
            command: &mut Command,
        ) -> Option<(Child, std::io::BufReader<std::process::ChildStdout>)> {
            use std::io::BufRead;
            let mut child = command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .ok()?;
            let mut out = std::io::BufReader::new(child.stdout.take().unwrap());
            let mut line = String::new();
            out.read_line(&mut line).ok()?;
            if line.trim() == "ready" {
                Some((child, out))
            } else {
                child.kill().ok();
                child.wait().ok();
                None
            }
        }

        fn stop(mut child: Child) {
            child.kill().unwrap();
            child.wait().unwrap();
        }

        #[test]
        fn the_proc_reader_sees_a_bind_mount_in_another_mount_namespace() {
            let temp = tempfile::tempdir().unwrap();
            let base = dunce::canonicalize(temp.path()).unwrap();
            let (folder, elsewhere) = (base.join("tree"), base.join("elsewhere"));
            std::fs::create_dir_all(folder.join("data")).unwrap();
            std::fs::create_dir(&elsewhere).unwrap();
            // A rootless namespace, as a sandbox or container runtime makes: the folder is
            // bound at another path and the process works there.
            let script = r#"mount --bind "$1" "$2" && cd "$2" && echo ready && exec sleep 600"#;
            let Some((child, _out)) = spawn_ready(
                Command::new("unshare")
                    .args(["-Urm", "sh", "-c", script, "sh"])
                    .arg(&folder)
                    .arg(&elsewhere),
            ) else {
                eprintln!("skipped: this host does not allow `unshare -Urm` and a bind mount");
                return;
            };
            let found = ProcFs::new().find_occupant(&folder).unwrap().unwrap();
            assert_eq!((found.pid, found.hold), (child.id(), Hold::Mount));
            assert_eq!(found.path, folder);
            // A bind of a subfolder is inside the folder as well.
            let found = ProcFs::new().find_occupant(&folder.join("data")).unwrap();
            assert_eq!(
                found, None,
                "a mount of the folder is not inside its subfolder"
            );
            stop(child);
            assert_eq!(ProcFs::new().find_occupant(&folder).unwrap(), None);
        }

        #[test]
        fn the_proc_reader_sees_a_thread_with_its_own_working_directory() {
            let temp = tempfile::tempdir().unwrap();
            let folder = dunce::canonicalize(temp.path()).unwrap();
            let elsewhere = tempfile::tempdir().unwrap();
            // The main thread stays where it started, as in `unshare(CLONE_FS)` plus `chdir`.
            let script = "import os, sys, threading, time\n\
                if not hasattr(os, 'unshare'):\n    print('unsupported', flush=True); time.sleep(600)\n\
                def work():\n    os.unshare(os.CLONE_FS)\n    os.chdir(sys.argv[1])\n    print('ready', flush=True)\n    time.sleep(600)\n\
                threading.Thread(target=work, daemon=True).start()\n\
                time.sleep(600)\n";
            let Some((child, _out)) = spawn_ready(
                Command::new("python3")
                    .args(["-c", script])
                    .arg(&folder)
                    .current_dir(elsewhere.path()),
            ) else {
                eprintln!("skipped: python3 with os.unshare is not available");
                return;
            };
            let found = ProcFs::new().find_occupant(&folder).unwrap().unwrap();
            assert_eq!(
                (found.pid, found.hold, found.name.as_str()),
                (child.id(), Hold::WorkingDirectory, "python3")
            );
            stop(child);
        }

        #[test]
        fn the_proc_reader_tells_an_unlinked_file_from_a_live_one_of_the_same_name() {
            let temp = tempfile::tempdir().unwrap();
            let folder = dunce::canonicalize(temp.path()).unwrap();
            let log = folder.join("build.log");
            std::fs::write(&log, "").unwrap();
            let other = tempfile::tempdir().unwrap();
            let mut child = Command::new("tail")
                .args(["-f", log.to_str().unwrap()])
                .current_dir(other.path())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            assert_eq!(
                ProcFs::new().find_occupant(&folder).unwrap().unwrap().pid,
                child.id()
            );
            // Unlink it and create a different file under the name the kernel now shows.
            std::fs::remove_file(&log).unwrap();
            std::fs::write(folder.join("build.log (deleted)"), "").unwrap();
            assert_eq!(ProcFs::new().find_occupant(&folder).unwrap(), None);
            child.kill().unwrap();
            child.wait().unwrap();
        }

        #[test]
        fn the_proc_reader_sees_a_process_working_in_a_folder_named_deleted() {
            let temp = tempfile::tempdir().unwrap();
            let folder = dunce::canonicalize(temp.path()).unwrap();
            let sub = folder.join("sub (deleted)");
            std::fs::create_dir(&sub).unwrap();
            let mut child = sleeper(&sub);
            let found = ProcFs::new().find_occupant(&folder).unwrap().unwrap();
            assert_eq!((found.pid, found.path), (child.id(), sub));
            child.kill().unwrap();
            child.wait().unwrap();
        }

        #[test]
        fn a_process_of_the_servers_user_that_cannot_be_read_is_counted_with_its_name() {
            let temp = tempfile::tempdir().unwrap();
            let folder = dunce::canonicalize(temp.path()).unwrap();
            // PR_SET_DUMPABLE = 4: the kernel then hides the process's links from other
            // processes of the same user.
            let script = "import ctypes, time\n\
                ctypes.CDLL(None).prctl(4, 0, 0, 0, 0)\n\
                print('ready', flush=True)\n\
                time.sleep(600)\n";
            let Some((child, _out)) = spawn_ready(Command::new("python3").args(["-c", script]))
            else {
                eprintln!("skipped: python3 is not available");
                return;
            };
            let scan = ProcFs::new().scan(&folder).unwrap();
            assert_eq!(scan.occupant, None);
            assert!(scan.skipped >= 1);
            assert!(
                scan.skipped_own_user.contains(&Skipped {
                    pid: child.id(),
                    name: "python3".into()
                }),
                "{:?}",
                scan.skipped_own_user
            );
            stop(child);
        }
    }
}
