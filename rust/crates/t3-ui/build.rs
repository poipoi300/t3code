use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    env, fs,
    path::{Path, PathBuf},
    process::Command,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let target = env::var("TARGET")?;
    println!("cargo:rustc-env=T3_BUILD_TARGET={target}");
    let root =
        PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").ok_or("missing manifest directory")?);
    let cargo = env::var_os("CARGO").ok_or("missing Cargo executable")?;
    let metadata: Value = serde_json::from_str(&cargo_output(
        &cargo,
        &root,
        &[
            "metadata",
            "--locked",
            "--offline",
            "--format-version",
            "1",
            "--filter-platform",
            &target,
        ],
    )?)?;
    let tree = cargo_output(
        &cargo,
        &root,
        &[
            "tree",
            "--locked",
            "--offline",
            "--edges",
            "normal",
            "--prefix",
            "none",
            "--format",
            "{p}",
            "--target",
            &target,
        ],
    )?;
    let shipped: BTreeSet<_> = tree
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            Some((parts.next()?, parts.next()?.strip_prefix('v')?))
        })
        .collect();
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("missing build output directory")?);
    let templates = root.join("../../../third-party-licenses/spdx/v3.28.0");
    println!("cargo:rerun-if-changed=Cargo.lock");
    println!("cargo:rerun-if-changed={}", templates.display());

    let mut entries = BTreeMap::new();
    for package in metadata["packages"]
        .as_array()
        .ok_or("missing Cargo packages")?
    {
        let manifest = Path::new(
            package["manifest_path"]
                .as_str()
                .ok_or("missing dependency manifest")?,
        );
        if package["source"].is_null() {
            println!("cargo:rerun-if-changed={}", manifest.display());
            continue;
        }
        let name = package["name"].as_str().ok_or("missing package name")?;
        let version = package["version"]
            .as_str()
            .ok_or("missing package version")?;
        if !shipped.contains(&(name, version)) {
            continue;
        }
        let license = package["license"]
            .as_str()
            .or_else(|| package["license_file"].as_str())
            .ok_or_else(|| format!("{name} {version} declares no license"))?;
        let directory = manifest.parent().ok_or("missing package directory")?;
        let notice = notice_text(directory, package, &templates, license)?;
        entries.insert(
            (name.to_owned(), version.to_owned()),
            json!({
                "name": name, "version": version, "license": license, "notice": notice,
                "source": package["repository"],
            }),
        );
    }
    for folder in ["assets/fonts", "assets/icons"] {
        println!("cargo:rerun-if-changed={folder}");
        for file in fs::read_dir(root.join(folder))? {
            let file = file?;
            let name = file.file_name();
            let Some(name) = name
                .to_str()
                .and_then(|name| name.strip_suffix("-LICENSE.txt"))
            else {
                continue;
            };
            let notice = fs::read_to_string(file.path())?;
            entries.insert((name.to_owned(), String::new()), json!({
                "name": name, "license": notice.lines().next().unwrap_or_default(), "notice": notice,
            }));
        }
    }
    let asset_config = root.join("../../../third-party-licenses.config.json");
    println!("cargo:rerun-if-changed={}", asset_config.display());
    println!("cargo:rerun-if-changed=assets/sounds");
    let asset_config: Value = serde_json::from_slice(&fs::read(asset_config)?)?;
    let sounds = fs::read_dir(root.join("assets/sounds"))?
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
            let notice = format!("{preamble}\n\n{}", license_template(&templates, license)?);
            entries.insert((name.to_owned(), String::new()), json!({
                "name": name, "license": license, "notice": notice, "source": asset["sourceUrl"],
            }));
        }
    }
    fs::write(
        out.join("licenses.json"),
        serde_json::to_vec(&entries.into_values().collect::<Vec<_>>())?,
    )?;
    Ok(())
}

fn cargo_output(
    cargo: &std::ffi::OsStr,
    directory: &Path,
    arguments: &[&str],
) -> Result<String, Box<dyn std::error::Error>> {
    let output = Command::new(cargo)
        .args(arguments)
        .current_dir(directory)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "Could not resolve dependencies for license notices: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(String::from_utf8(output.stdout)?)
}

fn notice_text(
    directory: &Path,
    package: &Value,
    templates: &Path,
    license: &str,
) -> std::io::Result<String> {
    let mut files: BTreeSet<PathBuf> = package["license_file"]
        .as_str()
        .map(|file| directory.join(file))
        .into_iter()
        .collect();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        if entry.file_type()?.is_file() && entry.file_name().to_str().is_some_and(is_notice) {
            files.insert(entry.path());
        }
    }
    if files.is_empty()
        && package["source"]
            .as_str()
            .is_some_and(|source| source.starts_with("git+"))
    {
        // The Cargo workspace's shared notice sits above each Git crate.
        for parent in directory.ancestors().skip(1) {
            let inherited = parent.join("LICENSE");
            if inherited.is_file() {
                files.insert(inherited);
                break;
            }
            if parent.join(".git").exists() {
                break;
            }
        }
    }
    if files.is_empty() {
        let mut texts = BTreeSet::new();
        for id in license.split(|character: char| {
            !character.is_ascii_alphanumeric() && !matches!(character, '.' | '-')
        }) {
            let text = license_template(templates, id)?;
            if !text.is_empty() {
                texts.insert(text);
            }
        }
        return Ok(texts.into_iter().collect::<Vec<_>>().join("\n\n"));
    }
    files
        .into_iter()
        .map(fs::read_to_string)
        .collect::<Result<Vec<_>, _>>()
        .map(|texts| texts.join("\n\n"))
}

fn license_template(templates: &Path, id: &str) -> std::io::Result<String> {
    let file = templates.join(format!("{id}.json"));
    if !file.is_file() {
        return Ok(String::new());
    }
    let content: Value = serde_json::from_slice(&fs::read(file)?)?;
    Ok(content["licenseText"]
        .as_str()
        .unwrap_or_default()
        .to_owned())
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
