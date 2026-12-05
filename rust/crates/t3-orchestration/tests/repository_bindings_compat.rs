//! Compatibility with bindings written by 830348c610.
#![cfg(unix)]
#![allow(clippy::unwrap_used)]

use serde_json::json;
use std::{fs, os::unix::fs::symlink, path::PathBuf};
use t3_orchestration::{
    api::RepositoryBindingStore, runtime::repository_bindings::FileRepositoryBindings,
};

const FIXTURES: &[(&str, &str)] = &[
    (
        "/fixture-root/a/",
        include_str!("fixtures/repository-bindings/slash.json"),
    ),
    (
        "/fixture-root/a/.",
        include_str!("fixtures/repository-bindings/dot.json"),
    ),
    (
        "/fixture-root/./a",
        include_str!("fixtures/repository-bindings/middle-dot.json"),
    ),
    (
        "/fixture-root//a",
        include_str!("fixtures/repository-bindings/double-slash.json"),
    ),
    (
        "//fixture-root/a",
        include_str!("fixtures/repository-bindings/leading-slash.json"),
    ),
    (
        "/fixture-root/b/../a",
        include_str!("fixtures/repository-bindings/parent.json"),
    ),
    (
        "/fixture-root/link/",
        include_str!("fixtures/repository-bindings/link-slash.json"),
    ),
    (
        "/fixture-root/gone/",
        include_str!("fixtures/repository-bindings/missing-slash.json"),
    ),
];

#[tokio::test]
async fn absolute_aliases_from_830348c610_survive_reads_and_writes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let prefix = root.to_str().unwrap();
    for name in ["a", "b", "unrelated"] {
        fs::create_dir(root.join(name)).unwrap();
    }
    symlink(root.join("a"), root.join("link")).unwrap();

    for (spelling, fixture) in FIXTURES {
        let scope = PathBuf::from(spelling.replace("/fixture-root", prefix));
        let path = root.join("bindings.json");
        let unrelated = root.join("unrelated");
        fs::write(&path, fixture.replace("/fixture-root", prefix)).unwrap();
        let store = FileRepositoryBindings::new(path);
        assert_eq!(
            store.get(&unrelated).await.unwrap(),
            Some(json!("unrelated"))
        );
        assert_eq!(store.get(&scope).await.unwrap(), Some(json!("saved")));
        store.put(&unrelated, json!("updated")).await.unwrap();
        assert_eq!(store.get(&scope).await.unwrap(), Some(json!("saved")));
        store.put(&scope, json!("trusted")).await.unwrap();
        assert_eq!(
            store.get(&scope).await.unwrap(),
            Some(json!("trusted")),
            "{scope:?}"
        );
        assert_eq!(store.get(&unrelated).await.unwrap(), Some(json!("updated")));
    }
}

#[tokio::test]
async fn trusting_an_old_dotted_alias_by_its_plain_path_refreshes_it() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let a = root.join("a");
    let other = root.join("other");
    fs::create_dir(&other).unwrap();
    symlink(&other, &a).unwrap();
    let path = root.join("bindings.json");
    fs::write(
        &path,
        include_str!("fixtures/repository-bindings/dot.json")
            .replace("/fixture-root", root.to_str().unwrap()),
    )
    .unwrap();
    let store = FileRepositoryBindings::new(path);
    assert_eq!(store.get(&a.join(".")).await.unwrap(), Some(json!("saved")));
    store.put(&a, json!("trusted")).await.unwrap();
    assert_eq!(
        store.get(&a.join(".")).await.unwrap(),
        Some(json!("trusted"))
    );
    assert_eq!(store.get(&a).await.unwrap(), Some(json!("trusted")));
}

#[tokio::test]
async fn trusting_an_old_parent_alias_replaces_only_its_exact_history() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let other = root.join("other");
    fs::create_dir(root.join("a")).unwrap();
    fs::create_dir_all(other.join("child")).unwrap();
    fs::create_dir(other.join("a")).unwrap();
    symlink(other.join("child"), root.join("b")).unwrap();
    let scope = root.join("b/../a");
    let path = root.join("bindings.json");
    fs::write(
        &path,
        include_str!("fixtures/repository-bindings/parent.json")
            .replace("/fixture-root", root.to_str().unwrap()),
    )
    .unwrap();
    let store = FileRepositoryBindings::new(path);
    assert_eq!(store.get(&scope).await.unwrap(), Some(json!("saved")));
    store.put(&scope, json!("trusted")).await.unwrap();
    assert_eq!(store.get(&scope).await.unwrap(), Some(json!("trusted")));
    assert_eq!(
        store.get(&root.join("a")).await.unwrap(),
        Some(json!("saved"))
    );
    assert_eq!(
        store.get(&other.join("a")).await.unwrap(),
        Some(json!("trusted"))
    );
}
