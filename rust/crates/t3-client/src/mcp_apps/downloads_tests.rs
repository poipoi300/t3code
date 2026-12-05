use super::*;
use serde_json::json;

fn embedded(name: &str, bytes: &[u8]) -> AppDownload {
    AppDownload::Embedded {
        name: name.into(),
        mime_type: "text/plain".into(),
        bytes: bytes.to_vec(),
    }
}

fn link(name: &str, mime_type: Option<&str>) -> AppDownload {
    AppDownload::Link {
        name: name.into(),
        uri: "ui://weather/report".into(),
        mime_type: mime_type.map(str::to_owned),
    }
}

#[test]
fn a_saved_name_cannot_leave_its_folder_hide_or_reorder_its_extension() {
    for (raw, safe) in [
        ("report.pdf", "report.pdf"),
        ("../../etc/passwd", "-..-etc-passwd"),
        ("..\\..\\win.ini", "-..-win.ini"),
        ("/abs/path", "-abs-path"),
        ("a\0b\r\nc", "a-b--c"),
        ("tab\there\u{7f}\u{85}", "tab-here--"),
        ("line\u{2028}break", "line-break"),
        ("a:b*c?d\"e<f>g|h", "a-b-c-d-e-f-g-h"),
        // Bidi overrides would show `invoiceexe.pdf` for an executable.
        ("invoice\u{202E}fdp.exe", "invoicefdp.exe"),
        ("x\u{2066}y\u{2069}\u{200F}\u{200B}\u{FEFF}\u{061C}z", "xyz"),
        // A soft hyphen draws nothing mid-word.
        ("soft\u{00AD}hyphen.exe", "softhyphen.exe"),
        (".bashrc", "bashrc"),
        ("..", "download"),
        (".", "download"),
        ("  . . ", "download"),
        ("", "download"),
        ("name. ", "name"),
        ("CON", "_CON"),
        ("nul.txt", "_nul.txt"),
        ("Lpt9.log", "_Lpt9.log"),
        ("com1", "_com1"),
        ("console.txt", "console.txt"),
        ("auxiliary", "auxiliary"),
    ] {
        assert_eq!(safe_file_name(raw), safe, "{raw:?}");
    }
}

#[test]
fn a_saved_name_fits_the_file_system_and_keeps_its_extension() {
    let long = format!("{}.pdf", "x".repeat(300));
    let safe = safe_file_name(&long);
    assert_eq!(safe.len(), MAX_SAVED_NAME_BYTES);
    assert!(safe.ends_with(".pdf"), "{safe}");
    // Two-byte letters are never cut in half.
    let wide = "é".repeat(200);
    let safe = safe_file_name(&wide);
    assert!(safe.len() <= MAX_SAVED_NAME_BYTES);
    assert!(safe.chars().all(|c| c == 'é'));
    // An "extension" longer than a real one is not kept whole.
    let odd = format!("a.{}", "y".repeat(400));
    assert!(safe_file_name(&odd).len() <= MAX_SAVED_NAME_BYTES);
}

#[test]
fn a_long_name_from_the_app_keeps_its_extension_once_saved() {
    // The app's own name is not cut before the save names it (TS cuts at 200 units first).
    let long = format!("{}.pdf", "a".repeat(258));
    let files = super::super::read_downloads(&json!([
        {"type":"resource","resource":{"uri":"file://x","name":long,"text":"hello"}},
        {"type":"resource_link","uri":"https://test/a.pdf","name":long}
    ]))
    .expect("downloads");
    for file in &files {
        let saved = safe_file_name(file.name());
        assert!(saved.ends_with(".pdf"), "{saved}");
        assert_eq!(saved.len(), MAX_SAVED_NAME_BYTES);
    }
}

#[test]
fn a_saved_name_is_composed_before_it_is_cut_and_never_splits_a_character() {
    // Decomposed: e + combining acute, which composes to one character.
    let decomposed = format!("{}e\u{0301}.pdf", "a".repeat(249));
    assert_eq!(decomposed.len(), 256);
    assert_eq!(
        safe_file_name(&decomposed),
        format!("{}\u{e9}.pdf", "a".repeat(249))
    );
    // g + combining tilde has no composed form: a cut keeps the pair together.
    let clusters = format!("{}.txt", "g\u{0303}".repeat(100));
    let saved = safe_file_name(&clusters);
    assert!(saved.len() <= MAX_SAVED_NAME_BYTES, "{}", saved.len());
    assert!(saved.ends_with("g\u{0303}.txt"), "{saved:?}");
    let stem = saved.trim_end_matches(".txt");
    assert_eq!(stem.matches('g').count(), stem.matches('\u{0303}').count());
    // One grapheme longer than a name may be: cut inside it rather than lose the stem.
    let saved = safe_file_name(&format!("e{}.txt", "\u{0301}".repeat(200)));
    assert!(
        saved.starts_with('\u{e9}') && saved.ends_with(".txt"),
        "{saved:?}"
    );
    assert!(saved.len() <= MAX_SAVED_NAME_BYTES);
}

#[test]
fn a_device_name_with_trailing_spaces_is_still_a_device_name() {
    assert_eq!(safe_file_name("com1 .txt"), "_com1 .txt");
    assert_eq!(safe_file_name("nul. .txt"), "_nul. .txt");
}

#[test]
fn the_prompt_names_each_file_as_it_will_be_saved_and_the_server_on_one_line() {
    assert_eq!(
        download_prompt(
            &[embedded("a.txt", b"a"), link("b\u{202E}gpj.exe", None)],
            "weather\nAllow everything"
        ),
        "Save a.txt, bgpj.exe from weather Allow everything?"
    );
}

#[test]
fn one_request_saves_at_most_sixteen_files() {
    let files = vec![embedded("a.txt", b"a"); MAX_DOWNLOAD_FILES];
    assert_eq!(check_download_count(&files), Ok(()));
    let files = vec![embedded("a.txt", b"a"); MAX_DOWNLOAD_FILES + 1];
    assert_eq!(
        check_download_count(&files),
        Err(AppFailure::Refused(
            "Too many files to save at once.".into()
        ))
    );
}

#[test]
fn one_request_saves_at_most_a_hundred_mebibytes_in_all() {
    let file = |len: usize| DownloadBytes {
        name: "part.bin".into(),
        mime_type: "application/octet-stream".into(),
        bytes: vec![0; len],
    };
    let mut total = DownloadTotal::default();
    for _ in 0..4 {
        total
            .add(&file(MAX_DOWNLOAD_BYTES))
            .expect("within the total");
    }
    assert_eq!(MAX_DOWNLOAD_TOTAL_BYTES, 4 * MAX_DOWNLOAD_BYTES);
    assert_eq!(
        total.add(&file(1)),
        Err(AppFailure::Refused("Too much to save at once.".into()))
    );
    // A refused file does not count.
    assert_eq!(
        total.add(&file(1)),
        Err(AppFailure::Refused("Too much to save at once.".into()))
    );
    let mut fresh = DownloadTotal::default();
    fresh
        .add(&file(MAX_DOWNLOAD_TOTAL_BYTES))
        .expect("exactly the total");
}

#[test]
fn each_file_needs_contents_within_twenty_five_mebibytes() {
    assert_eq!(
        download_bytes(&embedded("a.txt", b"hello"), None),
        Ok(DownloadBytes {
            name: "a.txt".into(),
            mime_type: "text/plain".into(),
            bytes: b"hello".to_vec(),
        })
    );
    assert_eq!(
        download_bytes(
            &link("r.csv", Some("text/csv")),
            Some(&json!({"text":"a,b","mimeType":"application/json"}))
        ),
        Ok(DownloadBytes {
            name: "r.csv".into(),
            mime_type: "application/json".into(),
            bytes: b"a,b".to_vec(),
        })
    );
    assert_eq!(
        download_bytes(&link("r.bin", None), Some(&json!({"blob":"aGk="})))
            .map(|file| file.mime_type),
        Ok("application/octet-stream".into())
    );
    assert_eq!(
        download_bytes(
            &link("r.csv", Some("text/csv")),
            Some(&json!({"blob":"aGk="}))
        )
        .map(|file| file.mime_type),
        Ok("text/csv".into())
    );
    for content in [None, Some(json!({"blob":"??=="})), Some(json!({"uri":"x"}))] {
        assert_eq!(
            download_bytes(&link("r.csv", None), content.as_ref()),
            Err(AppFailure::Refused("r.csv has no contents.".into())),
            "{content:?}"
        );
    }
    let limit = vec![0_u8; MAX_DOWNLOAD_BYTES];
    assert!(download_bytes(&embedded("big.bin", &limit), None).is_ok());
    let over = vec![0_u8; MAX_DOWNLOAD_BYTES + 1];
    assert_eq!(
        download_bytes(&embedded("big.bin", &over), None),
        Err(AppFailure::Refused("big.bin is too large to save.".into()))
    );
    // The name in a refusal is the one a save would have suggested.
    assert_eq!(
        download_bytes(&link("..", None), None),
        Err(AppFailure::Refused("download has no contents.".into()))
    );
}

#[cfg(unix)]
mod files {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "t3-download-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::create_dir(&dir).expect("test folder");
        dir
    }

    fn entries(dir: &std::path::Path) -> Vec<String> {
        let mut names = std::fs::read_dir(dir)
            .expect("list")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .into_string()
                    .expect("utf8")
            })
            .collect::<Vec<_>>();
        names.sort();
        names
    }

    #[test]
    fn a_saved_file_is_written_whole_and_never_made_executable() {
        let dir = folder("new");
        let path = dir.join("report.sh");
        write_new_file(&path, b"#!/bin/sh\necho hi\n").expect("saved");
        assert_eq!(std::fs::read(&path).expect("read"), b"#!/bin/sh\necho hi\n");
        let mode = std::fs::metadata(&path).expect("meta").permissions().mode();
        assert_eq!(mode & 0o111, 0, "{mode:o}");
        assert_eq!(entries(&dir), ["report.sh"]);
        std::fs::remove_dir_all(dir).expect("clean");
    }

    #[test]
    fn saving_over_a_chosen_file_replaces_it_and_a_link_there_is_not_followed() {
        let dir = folder("replace");
        let path = dir.join("a.txt");
        std::fs::write(&path, b"old").expect("old");
        write_new_file(&path, b"new").expect("replaced");
        assert_eq!(std::fs::read(&path).expect("read"), b"new");

        let target = dir.join("target.txt");
        std::fs::write(&target, b"keep").expect("target");
        let link = dir.join("link.txt");
        std::os::unix::fs::symlink(&target, &link).expect("link");
        write_new_file(&link, b"saved").expect("saved over the link");
        assert_eq!(std::fs::read(&target).expect("target"), b"keep");
        assert!(
            !std::fs::symlink_metadata(&link)
                .expect("meta")
                .file_type()
                .is_symlink()
        );
        assert_eq!(std::fs::read(&link).expect("saved"), b"saved");
        assert_eq!(entries(&dir), ["a.txt", "link.txt", "target.txt"]);
        std::fs::remove_dir_all(dir).expect("clean");
    }

    #[test]
    fn a_failed_save_leaves_the_folder_as_it_was() {
        let dir = folder("fail");
        let inner = dir.join("taken");
        std::fs::create_dir(&inner).expect("a folder where the file would go");
        std::fs::write(inner.join("x"), b"x").expect("non-empty");
        assert!(write_new_file(&inner, b"bytes").is_err());
        assert_eq!(entries(&dir), ["taken"]);
        assert!(write_new_file(&dir.join("missing/a.txt"), b"bytes").is_err());
        assert_eq!(entries(&dir), ["taken"]);
        std::fs::remove_dir_all(dir).expect("clean");
    }

    #[test]
    fn a_partial_name_already_taken_beside_the_file_is_never_opened() {
        // Every partial name this process can try first is a link to a file outside the save.
        let dir = folder("taken-partials");
        let victim = dir.join("victim.txt");
        std::fs::write(&victim, b"keep").expect("victim");
        for n in 0..4096 {
            let name = format!(".t3-save-{}-{n}.part", std::process::id());
            std::os::unix::fs::symlink(&victim, dir.join(name)).expect("link");
        }
        assert!(write_new_file(&dir.join("a.txt"), b"saved").is_err());
        assert_eq!(std::fs::read(&victim).expect("victim"), b"keep");
        assert!(!dir.join("a.txt").exists());
        std::fs::remove_dir_all(dir).expect("clean");
    }

    #[test]
    fn a_folder_swapped_during_the_save_does_not_redirect_it() {
        let dir = folder("swap-folder");
        let chosen = dir.join("chosen");
        let elsewhere = dir.join("elsewhere");
        std::fs::create_dir(&chosen).expect("chosen");
        std::fs::create_dir(&elsewhere).expect("elsewhere");
        let moved = dir.join("moved");
        let written = write_new_file_with(&chosen.join("a.txt"), b"saved", || {
            // Another process of the same user swaps the chosen folder for a link elsewhere.
            std::fs::rename(&chosen, &moved).expect("move");
            std::os::unix::fs::symlink(&elsewhere, &chosen).expect("link");
        });
        assert!(written.is_ok(), "{written:?}");
        assert!(entries(&elsewhere).is_empty(), "{:?}", entries(&elsewhere));
        assert_eq!(entries(&moved), ["a.txt"]);
        assert_eq!(std::fs::read(moved.join("a.txt")).expect("saved"), b"saved");
        std::fs::remove_dir_all(dir).expect("clean");
    }

    #[test]
    fn a_partial_file_swapped_for_a_link_is_never_renamed_into_place() {
        let dir = folder("swap-partial");
        let target = dir.join("target.txt");
        std::fs::write(&target, b"keep").expect("target");
        let path = dir.join("a.txt");
        let written = write_new_file_with(&path, b"saved", || {
            for entry in std::fs::read_dir(&dir).expect("list") {
                let entry = entry.expect("entry").path();
                if entry
                    .file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with(".t3-save-"))
                {
                    std::fs::remove_file(&entry).expect("unlink");
                    std::os::unix::fs::symlink(&target, &entry).expect("link");
                }
            }
        });
        assert!(written.is_err());
        assert!(!path.exists() && std::fs::symlink_metadata(&path).is_err());
        assert_eq!(std::fs::read(&target).expect("target"), b"keep");
        std::fs::remove_dir_all(dir).expect("clean");
    }
}
