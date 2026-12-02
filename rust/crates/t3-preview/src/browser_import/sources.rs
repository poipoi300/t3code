//! The browsers T3 Code can import from and the only directories it may read for them.
//!
//! Mirrors `apps/desktop/src/preview/BrowserImport/Sources.ts`. Linux is the only host this
//! slice reads; every source is `unsupportedPlatform` elsewhere (macOS Keychain and Safari come
//! with the Apple pass).
use std::path::{Path, PathBuf};
use t3_contracts::browser_import::BrowserImportSourceId;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engine {
    Chromium,
    Firefox,
    Safari,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HostPlatform {
    Linux,
    MacOs,
    Windows,
}

impl HostPlatform {
    pub fn current() -> Self {
        if cfg!(target_os = "linux") {
            Self::Linux
        } else if cfg!(target_os = "macos") {
            Self::MacOs
        } else {
            Self::Windows
        }
    }
}

/// Where a Linux source keeps its profiles, relative to a config or home directory.
#[derive(Clone, Copy, Debug)]
enum LinuxRoot {
    /// `$XDG_CONFIG_HOME` (or `~/.config`) joined with these segments.
    Config(&'static [&'static str]),
    /// `$CHROME_CONFIG_HOME` (falling back to the config home) joined with these segments.
    ChromeConfig(&'static [&'static str]),
    /// `$HOME` joined with these segments.
    Home(&'static [&'static str]),
}

#[derive(Clone, Copy, Debug)]
pub struct SourceDefinition {
    pub id: BrowserImportSourceId,
    pub name: &'static str,
    pub engine: Engine,
    platforms: &'static [HostPlatform],
    root: Option<LinuxRoot>,
    alternate_roots: &'static [LinuxRoot],
    /// The libsecret `application` attribute Chromium stores its Linux cookie key under.
    pub linux_secret_application: Option<&'static str>,
}

const ALL: &[HostPlatform] = &[
    HostPlatform::Linux,
    HostPlatform::MacOs,
    HostPlatform::Windows,
];
const MAC_LINUX: &[HostPlatform] = &[HostPlatform::MacOs, HostPlatform::Linux];
const MAC_ONLY: &[HostPlatform] = &[HostPlatform::MacOs];

const fn chromium(
    id: BrowserImportSourceId,
    name: &'static str,
    root: Option<LinuxRoot>,
    secret: Option<&'static str>,
) -> SourceDefinition {
    SourceDefinition {
        id,
        name,
        engine: Engine::Chromium,
        platforms: if root.is_some() { MAC_LINUX } else { MAC_ONLY },
        root,
        alternate_roots: &[],
        linux_secret_application: secret,
    }
}

pub const SOURCES: &[SourceDefinition] = &[
    chromium(
        BrowserImportSourceId::Chrome,
        "Chrome",
        Some(LinuxRoot::ChromeConfig(&["google-chrome"])),
        Some("chrome"),
    ),
    chromium(
        BrowserImportSourceId::Edge,
        "Microsoft Edge",
        Some(LinuxRoot::Config(&["microsoft-edge"])),
        Some("msedge"),
    ),
    chromium(
        BrowserImportSourceId::Brave,
        "Brave",
        Some(LinuxRoot::Config(&["BraveSoftware", "Brave-Browser"])),
        Some("brave"),
    ),
    // Vivaldi stores its Linux libsecret key under Chrome's application name.
    chromium(
        BrowserImportSourceId::Vivaldi,
        "Vivaldi",
        Some(LinuxRoot::Config(&["vivaldi"])),
        Some("chrome"),
    ),
    chromium(
        BrowserImportSourceId::Opera,
        "Opera",
        Some(LinuxRoot::Config(&["opera"])),
        Some("opera"),
    ),
    chromium(BrowserImportSourceId::Arc, "Arc", None, None),
    // Helium retains Chromium's libsecret application name on Linux.
    SourceDefinition {
        platforms: ALL,
        ..chromium(
            BrowserImportSourceId::Helium,
            "Helium",
            Some(LinuxRoot::Config(&["net.imput.helium"])),
            Some("chromium"),
        )
    },
    SourceDefinition {
        id: BrowserImportSourceId::Safari,
        name: "Safari",
        engine: Engine::Safari,
        platforms: MAC_ONLY,
        root: None,
        alternate_roots: &[],
        linux_secret_application: None,
    },
    SourceDefinition {
        id: BrowserImportSourceId::Firefox,
        name: "Firefox",
        engine: Engine::Firefox,
        platforms: ALL,
        root: Some(LinuxRoot::Home(&[".mozilla", "firefox"])),
        alternate_roots: &[LinuxRoot::Home(&[
            "snap", "firefox", "common", ".mozilla", "firefox",
        ])],
        linux_secret_application: None,
    },
    SourceDefinition {
        id: BrowserImportSourceId::Zen,
        name: "Zen",
        engine: Engine::Firefox,
        platforms: ALL,
        root: Some(LinuxRoot::Config(&["zen"])),
        alternate_roots: &[
            LinuxRoot::Home(&[".zen"]),
            LinuxRoot::Home(&[".var", "app", "app.zen_browser.zen", "zen"]),
        ],
        linux_secret_application: None,
    },
];

pub fn definition(id: BrowserImportSourceId) -> Option<&'static SourceDefinition> {
    SOURCES.iter().find(|source| source.id == id)
}

/// The directories a source may be read from, derived once from the environment. Nothing the
/// source's own files say can add to them.
#[derive(Clone, Debug)]
pub struct PathContext {
    pub platform: HostPlatform,
    pub home: PathBuf,
    pub linux_config_home: PathBuf,
    pub linux_chrome_config_home: PathBuf,
}

impl PathContext {
    pub fn from_env(platform: HostPlatform, var: impl Fn(&str) -> Option<String>) -> Self {
        let home = PathBuf::from(var("HOME").unwrap_or_default());
        let absolute = |name: &str| {
            var(name)
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
        };
        let linux_config_home = absolute("XDG_CONFIG_HOME").unwrap_or_else(|| home.join(".config"));
        let linux_chrome_config_home =
            absolute("CHROME_CONFIG_HOME").unwrap_or_else(|| linux_config_home.clone());
        Self {
            platform,
            home,
            linux_config_home,
            linux_chrome_config_home,
        }
    }

    pub fn system() -> Self {
        Self::from_env(HostPlatform::current(), |name| std::env::var(name).ok())
    }

    fn resolve(&self, root: &LinuxRoot) -> PathBuf {
        let (base, segments) = match root {
            LinuxRoot::Config(segments) => (&self.linux_config_home, segments),
            LinuxRoot::ChromeConfig(segments) => (&self.linux_chrome_config_home, segments),
            LinuxRoot::Home(segments) => (&self.home, segments),
        };
        segments
            .iter()
            .fold(base.clone(), |path, segment| path.join(segment))
    }
}

impl SourceDefinition {
    /// Whether this host can read the source at all. Only Linux is implemented.
    pub fn supported(&self, context: &PathContext) -> bool {
        context.platform == HostPlatform::Linux && self.platforms.contains(&HostPlatform::Linux)
    }

    /// The source's own user-data directory, then the alternate installs (Snap, Flatpak).
    pub fn roots(&self, context: &PathContext) -> Vec<PathBuf> {
        if !self.supported(context) || !context.home.is_absolute() {
            return Vec::new();
        }
        self.root
            .iter()
            .chain(self.alternate_roots)
            .map(|root| context.resolve(root))
            .collect()
    }
}

/// The cookie database file names inside a profile directory, best first. Chromium 96+ keeps
/// `Network/Cookies`; an upgrade leaves the older `Cookies` behind.
pub fn cookie_database_candidates(engine: Engine) -> &'static [&'static [&'static str]] {
    match engine {
        Engine::Firefox => &[&["cookies.sqlite"]],
        Engine::Safari => &[&["Cookies.binarycookies"]],
        Engine::Chromium => &[&["Network", "Cookies"], &["Cookies"]],
    }
}

pub fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}
