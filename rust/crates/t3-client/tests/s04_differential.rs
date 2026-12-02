#![cfg(not(target_arch = "wasm32"))]

use serde_json::{Value, json};
use std::{path::Path, process::Command};
use t3_client::{
    navigation::add_project_to_machine::{
        CloneProtocol, clone_url_for_protocol, clone_url_protocol,
    },
    operations::{get_clone_directory_path, normalize_pasted_clone_url},
    services::settings::panels::resolve_pasted_path,
};

#[test]
fn clone_url_and_destination_match_typescript() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(3)
        .unwrap();
    let output = Command::new("node")
        .current_dir(root)
        .args(["--input-type=module", "-e", r#"
            import { cloneUrlForProtocol, cloneUrlProtocol } from "./packages/shared/src/cloneUrl.ts";
            import { getCloneDirectoryPath, normalizePastedCloneUrl } from "./packages/client-runtime/src/operations/projects.ts";
            import { resolvePastedPath } from "./packages/shared/src/path.ts";
            const cases = [
              "https://localhost/team/repo.git", " git@localhost:owner/a b.git ",
              "ssh://user@localhost:2222/team/repo.git", "http://localhost/a%40b/r.git",
              "https://token@user@localhost/team/repo.git", "https://localhost/owner/%junk.git",
              "git@ssh.dev.azure.com:v3/company/team/repo",
              "https://dev.azure.com/company/team/_git/repo", "https://dev.azure.com/a/b/c",
              "git@[::1]:team/repo.git", "/tmp/repo.git", "C:\\team\\repo.git",
              "git clone https://localhost/owner/repo.git", "localhost:owner/repo.git",
              "https://localhost/owner/aux.git", "https://localhost/owner/repo.git?x=1#y",
            ];
            for (const prefix of ["", "git@", "ssh://", "https://", "http://", "ftp://", "ssh://user@", "git://", "HTTPS://"]) {
              for (const host of ["LOCALHOST", "localhost", "[::1]", "", "a@b", "bad host", "aux", "a@", "a@b@", "%zz", "a\\b"]) {
                for (const separator of [":", "/", "::", ":/", ":2222/", ":ab/", ":0/", "//"]) {
                  for (const path of ["org/repo.git", ".git", "org/.git", "org/x.git/?q", "org/../repo", "a b/r", "/org/r", ""]) {
                    cases.push(prefix + host + separator + path);
                  }
                }
              }
            }
            const paths = [
              ["~/", "~/\u0000/tmp/x"], ["~/", "~//tmp/x"], ["/workspace/", "/workspace/relative"],
              ["C:\\", "C:\\D:\\repo"], ["/workspace/", "/workspace/~/other"], ["", "/tmp"],
            ];
            process.stdout.write(JSON.stringify({
              urls: cases.map(url => [
                url, cloneUrlProtocol(url), cloneUrlForProtocol(url, "ssh"),
                cloneUrlForProtocol(url, "https"), getCloneDirectoryPath(url, true),
                normalizePastedCloneUrl(url),
              ]),
              paths: paths.map(([previous, next]) => [previous, next, resolvePastedPath(previous, next)]),
            }));
        "#])
        .output().expect("TypeScript oracle");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cases: Value = serde_json::from_slice(&output.stdout).expect("oracle results");
    for case in cases["paths"].as_array().expect("path cases") {
        let previous = case[0].as_str().expect("previous path");
        let next = case[1].as_str().expect("next path");
        assert_eq!(
            json!(resolve_pasted_path(previous, next)),
            case[2],
            "{case}"
        );
    }
    let mut mismatches = Vec::new();
    for case in cases["urls"].as_array().expect("URL cases") {
        let url = case[0].as_str().expect("fixture URL");
        let actual = [
            json!(clone_url_protocol(url).map(CloneProtocol::as_str)),
            json!(clone_url_for_protocol(url, CloneProtocol::Ssh)),
            json!(clone_url_for_protocol(url, CloneProtocol::Https)),
            json!(get_clone_directory_path(url, true, None)),
            json!(normalize_pasted_clone_url(url)),
        ];
        if actual.as_slice() != &case.as_array().expect("oracle row")[1..] {
            mismatches.push(format!("{url:?} actual={actual:?} TS={case}"));
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} mismatches\n{}",
        mismatches.len(),
        mismatches
            .iter()
            .take(30)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
