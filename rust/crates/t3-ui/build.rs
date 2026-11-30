use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

type BuildResult<T> = Result<T, Box<dyn std::error::Error>>;
type Entries = BTreeMap<(String, String), Value>;

fn main() -> BuildResult<()> {
    let target = env::var("TARGET")?;
    let target_os = env::var("CARGO_CFG_TARGET_OS")?;
    println!("cargo:rustc-env=T3_BUILD_TARGET={target}");
    let root =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest directory")?);
    let cargo = env::var_os("CARGO").ok_or("missing Cargo executable")?;
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("missing build output directory")?);
    let workspace = root.join("../..").canonicalize()?;
    let shell = workspace.join("shells");
    let templates = root.join("../../../third-party-licenses/spdx/v3.28.0");
    let mut inventory = Inventory {
        cargo: &cargo,
        target: &target,
        templates: &templates,
        out: &out,
        entries: Entries::new(),
        missing_graphs: Vec::new(),
    };
    watch(&templates);

    let ui = inventory.graph(&root.join("Cargo.toml"), "t3-ui", None)?;
    let nsh = ui
        .iter()
        .find(|package| package["name"] == "nsh-core")
        .ok_or("t3-ui has no resolved nsh-core")?;
    let nsh_root = package_directory(nsh)?
        .ancestors()
        .nth(2)
        .ok_or("missing NSH checkout")?;
    let nsh_source = nsh["source"].as_str().ok_or("missing NSH Git source")?;

    if matches!(target_os.as_str(), "linux" | "macos" | "windows") {
        watch(&workspace.join("Cargo.lock"));
        inventory.optional_graph("t3-server", || Ok(workspace.join("Cargo.toml")), None);
        inventory.optional_graph(
            "t3-desktop",
            || desktop_manifest(&cargo, &target, &shell, &workspace, &out, nsh_source),
            None,
        );
    }

    let runner_os = if target.starts_with("wasm32-") {
        "web"
    } else {
        &target_os
    };
    if matches!(
        runner_os,
        "web" | "android" | "ios" | "linux" | "macos" | "windows"
    ) {
        let runner = shell.join(".nsh/rust").join(format!("rust-{runner_os}"));
        let seed = shell.join("packaging.Cargo.lock");
        watch(&seed);
        // NSH's wrapper owns this workspace and creates it before the release build.
        // A standalone UI build has no generated runner to resolve.
        let manifest = runner.join("Cargo.toml");
        if manifest.is_file() {
            let package = format!("nsh-app-t3-ui-rust-{runner_os}");
            inventory.optional_graph(&package, || Ok(manifest), Some(nsh_root));
        }
    }

    add_assets(&root, nsh_root, &templates, &mut inventory.entries)?;
    if target_os == "linux" {
        for (name, license, source) in [
            (
                "GTK 4",
                "LGPL-2.1-or-later",
                "https://gitlab.gnome.org/GNOME/gtk",
            ),
            (
                "WebKitGTK 6.0",
                "LGPL-2.1-or-later AND BSD-2-Clause",
                "https://webkitgtk.org/",
            ),
        ] {
            inventory.entries.insert(
                (name.into(), String::new()),
                json!({
                    "name": name, "license": license, "source": source, "whenBundled": true,
                    "notice": "Applies when this library is included in the Linux distribution. See the project source for the licenses and copyright notices for the bundled version.",
                }),
            );
        }
    }
    fs::write(
        out.join("licenses.json"),
        serde_json::to_vec(&json!({
            "entries": inventory.entries.into_values().collect::<Vec<_>>(),
            "missingGraphs": inventory.missing_graphs,
        }))?,
    )?;
    Ok(())
}

struct Inventory<'a> {
    cargo: &'a std::ffi::OsStr,
    target: &'a str,
    templates: &'a Path,
    out: &'a Path,
    entries: Entries,
    missing_graphs: Vec<String>,
}

impl Inventory<'_> {
    fn optional_graph(
        &mut self,
        package: &str,
        manifest: impl FnOnce() -> BuildResult<PathBuf>,
        nsh_checkout: Option<&Path>,
    ) {
        let result = manifest().and_then(|manifest| self.graph(&manifest, package, nsh_checkout));
        if let Err(error) = result {
            println!(
                "cargo:warning=License notices could not resolve {package}: {}",
                error.to_string().lines().next().unwrap_or_default()
            );
            self.missing_graphs.push(package.to_owned());
        }
    }

    fn graph(
        &mut self,
        manifest: &Path,
        package: &str,
        nsh_checkout: Option<&Path>,
    ) -> BuildResult<Vec<Value>> {
        let persistent = !manifest.starts_with(self.out);
        if persistent {
            watch(manifest);
        }
        let metadata: Value = serde_json::from_str(&cargo_output(
            self.cargo,
            manifest,
            &[
                "metadata",
                "--locked",
                "--offline",
                "--format-version",
                "1",
                "--filter-platform",
                self.target,
            ],
        )?)?;
        if persistent {
            watch(
                &Path::new(
                    metadata["workspace_root"]
                        .as_str()
                        .ok_or("missing Cargo workspace root")?,
                )
                .join("Cargo.lock"),
            );
        }
        let tree = cargo_output(
            self.cargo,
            manifest,
            &[
                "tree",
                "--locked",
                "--offline",
                "--package",
                package,
                "--edges",
                "normal,no-proc-macro",
                "--prefix",
                "none",
                "--format",
                "{p}",
                "--target",
                self.target,
            ],
        )?;
        let shipped: BTreeSet<_> = tree
            .lines()
            .filter_map(|line| {
                let mut parts = line.split_whitespace();
                Some((parts.next()?, parts.next()?.strip_prefix('v')?))
            })
            .collect();

        let packages = metadata["packages"]
            .as_array()
            .ok_or("missing Cargo packages")?;
        let mut graph_entries = Entries::new();
        for package in packages {
            let name = package["name"].as_str().ok_or("missing package name")?;
            let version = package["version"]
                .as_str()
                .ok_or("missing package version")?;
            if !shipped.contains(&(name, version)) {
                continue;
            }
            let directory = package_directory(package)?;
            let is_nsh_path = nsh_checkout.is_some_and(|root| directory.starts_with(root));
            if !is_nsh_path && package["source"].is_null() {
                if !directory.starts_with(self.out) {
                    watch(&directory.join("Cargo.toml"));
                }
                continue;
            }
            let license = package["license"]
                .as_str()
                .or_else(|| package["license_file"].as_str())
                .ok_or_else(|| format!("{name} {version} declares no license"))?;
            let (notice, fallback) =
                notice_text(directory, package, self.templates, license, is_nsh_path)?;
            if fallback {
                println!("cargo:warning=No complete published license notice for {name} {version}");
            }
            let source = project_source(package, name, version)
                .or_else(|| is_nsh_path.then(|| "https://github.com/poipoi300/nsh".to_owned()));
            insert_notice(
                &mut graph_entries,
                name,
                version,
                license,
                &notice,
                source.as_deref(),
            );
            if name == "onig_sys" {
                add_file(
                    &mut graph_entries,
                    "Oniguruma",
                    "",
                    "BSD-2-Clause",
                    "https://github.com/kkos/oniguruma",
                    &directory.join("oniguruma/COPYING"),
                )?;
            }
        }
        self.entries.extend(graph_entries);
        Ok(packages.clone())
    }
}

fn desktop_manifest(
    cargo: &std::ffi::OsStr,
    target: &str,
    shell: &Path,
    workspace: &Path,
    out: &Path,
    nsh_source: &str,
) -> BuildResult<PathBuf> {
    let template = shell.join("desktop/Cargo.toml.in");
    let lock = shell.join("desktop/Cargo.lock");
    watch(&template);
    watch(&lock);
    let (git, pinned) = nsh_source
        .strip_prefix("git+")
        .and_then(|source| source.split_once("?rev="))
        .ok_or("NSH is not pinned to a Git revision")?;
    let revision = pinned.split('#').next().ok_or("missing NSH revision")?;
    let crates = serde_json::to_string(&workspace.join("crates"))?;
    let crates = crates.trim_matches('"');
    let manifest = fs::read_to_string(template)?
        .replace("@NSH_GIT@", git)
        .replace("@NSH_REV@", revision)
        .replace("../../crates/", &format!("{crates}/"));
    let directory = out.join("license-desktop");
    fs::create_dir_all(&directory)?;
    fs::write(directory.join("Cargo.toml"), manifest)?;
    fs::write(directory.join("Cargo.lock"), fs::read(lock)?)?;
    fs::create_dir_all(directory.join("src"))?;
    fs::write(directory.join("src/main.rs"), "fn main() {}\n")?;
    let manifest = directory.join("Cargo.toml");
    // Resolve from the shipped lock's seed. The UI and server can change
    // independently of the generated shell and its lock never gets written here.
    cargo_output(
        cargo,
        &manifest,
        &["tree", "--offline", "--edges", "normal", "--target", target],
    )?;
    Ok(manifest)
}

fn cargo_output(
    cargo: &std::ffi::OsStr,
    manifest: &Path,
    arguments: &[&str],
) -> BuildResult<String> {
    let output = Command::new(cargo)
        .args(arguments)
        .arg("--manifest-path")
        .arg(manifest)
        .output()?;
    if !output.status.success() {
        return Err(String::from_utf8_lossy(&output.stderr)
            .trim()
            .to_owned()
            .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn watch(path: &Path) {
    println!("cargo:rerun-if-changed={}", path.display());
}

fn package_directory(package: &Value) -> BuildResult<&Path> {
    Path::new(
        package["manifest_path"]
            .as_str()
            .ok_or("missing manifest path")?,
    )
    .parent()
    .ok_or_else(|| "missing package directory".into())
}

fn project_source(package: &Value, name: &str, version: &str) -> Option<String> {
    let source = package["source"].as_str().unwrap_or_default();
    let git = source
        .strip_prefix("git+")
        .and_then(|s| s.split(['?', '#']).next());
    package["repository"]
        .as_str()
        .or(git)
        .filter(|url| url.starts_with("https://") || url.starts_with("http://"))
        .map(str::to_owned)
        .or_else(|| {
            source
                .starts_with("registry+")
                .then(|| format!("https://crates.io/crates/{name}/{version}"))
        })
}

fn insert_notice(
    entries: &mut Entries,
    name: &str,
    version: &str,
    license: &str,
    notice: &str,
    source: Option<&str>,
) {
    entries.insert(
        (name.to_owned(), version.to_owned()),
        json!({"name": name, "version": version, "license": license, "notice": notice, "source": source}),
    );
}

fn add_file(
    entries: &mut Entries,
    name: &str,
    version: &str,
    license: &str,
    source: &str,
    path: &Path,
) -> BuildResult<()> {
    watch(path);
    insert_notice(
        entries,
        name,
        version,
        license,
        &fs::read_to_string(path)?,
        Some(source),
    );
    Ok(())
}

fn add_assets(root: &Path, nsh: &Path, templates: &Path, entries: &mut Entries) -> BuildResult<()> {
    for (name, license, source, file) in [
        (
            "INTER",
            "OFL-1.1",
            "https://github.com/rsms/inter",
            "assets/fonts/INTER-LICENSE.txt",
        ),
        (
            "LUCIDE",
            "ISC",
            "https://github.com/lucide-icons/lucide",
            "assets/icons/LUCIDE-LICENSE.txt",
        ),
    ] {
        add_file(entries, name, "", license, source, &root.join(file))?;
    }
    add_file(
        entries,
        "KaTeX mathematical fonts",
        "",
        "OFL-1.1",
        "https://github.com/KaTeX/KaTeX",
        &nsh.join("crates/nsh-base/fonts/katex.LICENSE.txt"),
    )?;
    let browser_licenses = nsh.join("crates/nsh-platform-web/web/browser/LICENSES.txt");
    watch(&browser_licenses);
    let browser_notices = fs::read_to_string(browser_licenses)?.replace("\r\n", "\n");
    let mut npm = browser_notices.trim().split("\n\n\n");
    for (name, license, source) in [
        (
            "base64-js",
            "MIT",
            "https://github.com/beatgammit/base64-js",
        ),
        (
            "ieee754",
            "BSD-3-Clause",
            "https://github.com/feross/ieee754",
        ),
        ("buffer", "MIT", "https://github.com/feross/buffer"),
        (
            "path-browserify",
            "MIT",
            "https://github.com/browserify/path-browserify",
        ),
    ] {
        let (heading, notice) = npm
            .next()
            .and_then(|block| block.split_once('\n'))
            .ok_or("missing NSH vendored npm notice")?;
        let version = heading
            .strip_prefix(name)
            .and_then(|tail| tail.strip_prefix(' '))
            .ok_or("unexpected NSH vendored npm notice")?;
        insert_notice(entries, name, version, license, notice.trim(), Some(source));
    }
    if npm.next().is_some() {
        return Err("unlisted NSH vendored npm notice".into());
    }

    let config = root.join("../../../third-party-licenses.config.json");
    let sounds = root.join("assets/sounds");
    watch(&config);
    watch(&sounds);
    let asset_config: Value = serde_json::from_slice(&fs::read(config)?)?;
    let sounds = fs::read_dir(sounds)?
        .map(|file| file.map(|file| file.file_name().to_string_lossy().into_owned()))
        .collect::<std::io::Result<Vec<_>>>()?;
    for asset in asset_config["customNotices"]
        .as_array()
        .into_iter()
        .flatten()
    {
        let preamble = asset["generatedNotices"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|notice| notice["preamble"].as_array().into_iter().flatten())
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n\n");
        if sounds.iter().any(|file| preamble.contains(file)) {
            let name = asset["name"].as_str().ok_or("missing asset name")?;
            let license = asset["license"].as_str().ok_or("missing asset license")?;
            let (text, _) = spdx_notice(templates, license)?;
            let notice = format!("{preamble}\n\n{text}");
            insert_notice(
                entries,
                name,
                "",
                license,
                &notice,
                asset["sourceUrl"].as_str(),
            );
        }
    }
    Ok(())
}

fn notice_text(
    directory: &Path,
    package: &Value,
    templates: &Path,
    license: &str,
    is_nsh_path: bool,
) -> std::io::Result<(String, bool)> {
    let mut files: BTreeSet<PathBuf> = package["license_file"]
        .as_str()
        .map(|file| directory.join(file))
        .into_iter()
        .collect();
    find_notices(directory, true, &mut files)?;
    if package["source"]
        .as_str()
        .is_some_and(|source| source.starts_with("git+"))
        || is_nsh_path
    {
        // Check the workspace's own notices as well as files inside this crate.
        for parent in directory.ancestors().skip(1) {
            find_notices(parent, false, &mut files)?;
            if parent.join(".git").exists() {
                break;
            }
        }
    }
    let mut texts = BTreeSet::new();
    for file in files {
        watch(&file);
        match fs::read_to_string(file) {
            Ok(text) if !text.trim().is_empty() && !has_placeholder(&text) => {
                texts.insert(text);
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::InvalidData => {}
            Err(error) => return Err(error),
        }
    }
    if texts.is_empty() {
        return spdx_notice(templates, license);
    }
    Ok((texts.into_iter().collect::<Vec<_>>().join("\n\n"), false))
}

fn find_notices(
    directory: &Path,
    recursive: bool,
    files: &mut BTreeSet<PathBuf>,
) -> std::io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if kind.is_file() && is_notice(name) {
            files.insert(entry.path());
        } else if recursive && kind.is_dir() && !name.starts_with('.') && name != "target" {
            find_notices(&entry.path(), true, files)?;
        }
    }
    Ok(())
}

fn has_placeholder(text: &str) -> bool {
    text.contains("<year>") || text.contains("<copyright holders>")
}

fn spdx_notice(templates: &Path, license: &str) -> std::io::Result<(String, bool)> {
    let mut names = Vec::new();
    let mut texts = BTreeSet::new();
    let mut missing = false;
    for id in license
        .split(|character: char| {
            !character.is_ascii_alphanumeric() && !matches!(character, '.' | '-')
        })
        .filter(|id| !matches!(*id, "" | "AND" | "OR" | "WITH"))
    {
        let file = templates.join(format!("{id}.json"));
        if !file.is_file() {
            names.push(id.to_owned());
            missing = true;
            continue;
        }
        let content: Value = serde_json::from_slice(&fs::read(file)?)?;
        names.push(content["name"].as_str().unwrap_or(id).to_owned());
        let text = content["licenseText"].as_str().unwrap_or_default();
        if text.trim().is_empty() || has_placeholder(text) {
            missing = true;
        } else {
            texts.insert(text.to_owned());
        }
    }
    if missing || texts.is_empty() {
        return Ok((
            format!(
                "{}\n\nA complete published notice was unavailable. See project source.",
                names.join(" / ")
            ),
            true,
        ));
    }
    Ok((texts.into_iter().collect::<Vec<_>>().join("\n\n"), false))
}

fn is_notice(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    ["license", "licence", "copying", "notice", "copyright"]
        .iter()
        .any(|prefix| {
            name.strip_prefix(prefix)
                .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with(['-', '.', '_']))
        })
}
