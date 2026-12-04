use super::*;
use crate::{
    ClientError, ClientStore,
    composition::{ClientRuntime, Spawner},
    navigation::new_thread::Destination,
    testing::{
        CallKind,
        environment::{self, EnvironmentPlatform, FakeEnvironment},
    },
    thread_views::composer::{attachment_intake::resource_from_uri, web_sessions},
    types::{ThreadId, ThreadKey},
    workspace::projects::{EnvironmentProject, GroupingSettings, build_project_groups},
};
use futures::{FutureExt, executor::LocalPool, task::LocalSpawnExt};
use serde_json::json;
use t3_contracts::environment::ExecutionEnvironmentPlatformOs as Os;

fn lane_fixture() -> (
    LocalPool,
    Spawner,
    FakeEnvironment,
    ClientRuntime<EnvironmentPlatform>,
) {
    lane_fixture_at("http://localhost:5181", &[])
}

fn lane_fixture_at(
    origin: &str,
    extra_methods: &[&'static str],
) -> (
    LocalPool,
    Spawner,
    FakeEnvironment,
    ClientRuntime<EnvironmentPlatform>,
) {
    let mut pool = LocalPool::new();
    let spawner = pool.spawner();
    let spawn: Spawner = Rc::new(move |future| spawner.spawn_local(future).expect("spawn fixture"));
    let server = FakeEnvironment::at_origin("local", origin, spawn.clone());
    server.set_shell(environment::shell(&[("same-id", "Local thread")]));
    server.set_permissions(&[
        "orchestration:read",
        "orchestration:operate",
        "filesystem:read",
    ]);
    server.register("projects.mutate", CallKind::Unary);
    for &method in extra_methods {
        server.register(method, CallKind::Unary);
    }
    server.edit_config(|config| {
        config["environment"]["platform"]["os"] = json!("linux");
        config["environment"]["capabilities"]["fileAttachments"] = json!({"maxUploadBytes": 1024});
        config["settings"]["defaultThreadEnvMode"] = json!("local");
    });
    let client = ClientRuntime::new(
        server.platform(),
        ClientStore::default(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        spawn.clone(),
    );
    pool.run_until(client.pair(server.pairing()))
        .expect("pair localhost");
    pool.run_until_stalled();
    (pool, spawn, server, client)
}

use std::rc::Rc;

fn seed_draft(
    client: &ClientRuntime<EnvironmentPlatform>,
    id: &str,
    prompt: &str,
    created_at: &str,
) {
    let drafts = client.composer_drafts();
    drafts
        .update(|document| {
            web_sessions::set_logical_project(
                document,
                id,
                &t3_contracts::environment::ScopedProjectRef {
                    environment_id: EnvironmentId("local".into()),
                    project_id: ProjectId("project".into()),
                },
                id,
                &json!({}),
                created_at,
                &BTreeSet::new(),
            );
            Ok(())
        })
        .expect("seed session");
    drafts
        .set_prompt_key(id, prompt.into(), 0)
        .expect("seed content");
}

#[test]
fn lane_33_draft_discard_backs_undo_and_preserves_new_content() {
    let (mut pool, _, _, client) = lane_fixture();
    let drafts = client.composer_drafts();
    pool.run_until(drafts.load()).expect("load drafts");
    seed_draft(&client, "draft-a", "Original", environment::NOW);
    let actions = client.thread_actions();
    assert!(actions.discard_sidebar_draft("draft-a").expect("discard"));
    assert!(sidebar_drafts(&drafts.document().borrow()).rows.is_empty());
    assert_eq!(
        actions.thread_undo_notice().expect("undo notice").action,
        "Discarded"
    );
    assert_eq!(
        pool.run_until(actions.undo_latest_thread_action())
            .expect("restore"),
        1
    );
    assert_eq!(drafts.view_key("draft-a").prompt.as_ref(), "Original");
    assert_eq!(
        drafts.document().borrow()["logicalProjectDraftThreadKeyByLogicalProjectKey"]["draft-a"],
        "draft-a"
    );

    assert!(
        actions
            .discard_sidebar_draft("draft-a")
            .expect("discard again")
    );
    seed_draft(&client, "draft-a", "New content", environment::NOW);
    let result = pool
        .run_until(actions.undo_latest_thread_action())
        .expect_err("preserve newer edits");
    assert_eq!(result.to_string(), "The draft has new content.");
    assert_eq!(drafts.view_key("draft-a").prompt.as_ref(), "New content");
}

#[test]
fn lane_33_undo_preserves_a_session_promoted_in_another_window() {
    use crate::thread_views::composer::web_drafts::mark_promoting;

    let (mut pool, _, _, client) = lane_fixture();
    let drafts = client.composer_drafts();
    pool.run_until(drafts.load()).expect("load drafts");
    seed_draft(&client, "draft-a", "Original", environment::NOW);
    let document = drafts.document();
    let session = document.borrow()["draftThreadsByThreadKey"]["draft-a"].clone();
    let actions = client.thread_actions();
    assert!(actions.discard_sidebar_draft("draft-a").expect("discard"));

    let promoted_to = json!({"environmentId":"local","threadId":"promoted-thread"});
    drafts
        .update(|document| {
            document["draftThreadsByThreadKey"]["draft-a"] = session;
            assert!(mark_promoting(document, "draft-a", Some(&promoted_to)));
            Ok(())
        })
        .expect("store the other window's promoted session");
    assert!(document.borrow()["draftsByThreadKey"]["draft-a"].is_null());
    let promoted = document.borrow()["draftThreadsByThreadKey"]["draft-a"].clone();

    let error = pool
        .run_until(actions.undo_latest_thread_action())
        .expect_err("Undo must refuse the promoted session");
    assert_eq!(error.to_string(), "The draft has new content.");
    assert_eq!(
        document.borrow()["draftThreadsByThreadKey"]["draft-a"],
        promoted
    );
    assert!(document.borrow()["draftsByThreadKey"]["draft-a"].is_null());
}

#[test]
fn lane_33_discard_retires_the_attachment_driver_and_expiry_releases_the_upload() {
    use crate::thread_views::composer::{attachment_intake::IncomingFile, target::ComposerTarget};

    let mint = "attachments.createUploadUrl";
    let delete = "attachments.delete";
    let (mut pool, _, server, client) = lane_fixture_at("http://localhost:5181", &[mint, delete]);
    let drafts = client.composer_drafts();
    pool.run_until(drafts.load()).expect("load drafts");
    seed_draft(&client, "draft-a", "Original", environment::NOW);
    server.reply(
        mint,
        Ok(json!({
            "attachmentId":"uploaded-notes",
            "relativeUrl":"/api/upload/signed",
            "expiresAt":10000,
        })),
    );
    server.http_reply("POST", "/api/upload/signed", Ok((200, Value::Null)));
    server.reply(delete, Ok(Value::Null));

    let target = ComposerTarget::Draft {
        draft_id: "draft-a".into(),
        environment_id: Some(EnvironmentId("local".into())),
    };
    let original = client
        .composer_attachments(&target)
        .expect("original session");
    pool.run_until(original.intake_bytes(vec![IncomingFile {
        name: "notes.txt".into(),
        mime: "text/plain".into(),
        bytes: b"notes".to_vec(),
        source: None,
        insertion: None,
    }]))
    .expect("stage the file");
    pool.run_until_stalled();
    assert_eq!(
        original.uploaded_references(),
        [("local".to_owned(), "uploaded-notes".to_owned())]
    );

    let actions = client.thread_actions();
    assert!(actions.discard_sidebar_draft("draft-a").expect("discard"));
    let reopened = client
        .composer_attachments(&target)
        .expect("reopen the same draft id");
    // Each attachment session owns its own cleanup queue.
    assert!(
        !Rc::ptr_eq(&original.cleanup(), &reopened.cleanup()),
        "discard must retire the attachment driver"
    );
    assert!(actions.thread_undo_notice().is_some());
    pool.run_until_stalled();
    assert!(
        server.calls(delete).is_empty(),
        "Undo still owns the upload"
    );

    server.platform().fake.advance(5_001);
    assert!(actions.thread_undo_notice().is_none());
    pool.run_until_stalled();
    assert_eq!(
        server.calls(delete),
        [json!({"attachmentId":"uploaded-notes"})]
    );
}

#[test]
fn lane_33_draft_list_and_discard_exclude_promoted_sessions() {
    let (mut pool, _, _, client) = lane_fixture();
    let drafts = client.composer_drafts();
    pool.run_until(drafts.load()).expect("load drafts");
    seed_draft(
        &client,
        "draft-a",
        "First line\nSecond line",
        environment::NOW,
    );
    seed_draft(
        &client,
        "draft-b",
        "Promoted draft",
        "2026-06-21T00:00:00.000Z",
    );
    drafts
        .update(|document| {
            document["draftThreadsByThreadKey"]["draft-b"]["promotedTo"] = json!({
                "environmentId":"local","threadId":"same-id"
            });
            Ok(())
        })
        .expect("mark promotion");
    let rows = sidebar_drafts(&drafts.document().borrow()).rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].preview, DraftPreview::Prompt("First line".into()));
    assert!(
        !client
            .thread_actions()
            .discard_sidebar_draft("draft-b")
            .expect("stale menu click")
    );
    assert_eq!(drafts.view_key("draft-b").prompt.as_ref(), "Promoted draft");
}

#[test]
fn lane_33_environment_badges_choose_the_first_remote_mark() {
    let base = environment::shell(&[]);
    let local = EnvironmentId("local".into());
    let projects = ["local", "remote-a", "remote-b", "remote-c"].map(|id| {
        let mut project = base["projects"][0].clone();
        project["repositoryIdentity"] = json!({"canonicalKey":"github.com/t3/code",
            "locator":{"source":"git-remote","remoteName":"origin","remoteUrl":"https://github.com/t3/code.git"}});
        EnvironmentProject {
            environment: EnvironmentId(id.into()),
            project: serde_json::from_value(project).expect("canonical project"),
            is_scratch: false,
        }
    });
    let groups = build_project_groups(&projects, &GroupingSettings::default(), Some(&local), true);
    let badge = project_environment_badge(
        &groups[0],
        Some(&local),
        |id| {
            Some(
                if id.0 == "remote-a" {
                    "Zeus"
                } else {
                    "Build VM"
                }
                .into(),
            )
        },
        |id| {
            if id.0 == "remote-b" {
                EnvironmentMachineKind::Cloud
            } else {
                EnvironmentMachineKind::Linux
            }
        },
    )
    .expect("environment badge");
    assert!(badge.also_here);
    assert_eq!(badge.labels, "Build VM, Zeus");
    assert_eq!(machine_label(badge.machine), "Cloud VM");
    assert_eq!(machine_label(EnvironmentMachineKind::Linux), "Linux/WSL");
    let local_only = build_project_groups(
        &projects[..1],
        &GroupingSettings::default(),
        Some(&local),
        true,
    );
    assert!(
        project_environment_badge(
            &local_only[0],
            Some(&local),
            |_| None,
            |_| EnvironmentMachineKind::Server
        )
        .is_none()
    );
}

struct DropFixture(std::path::PathBuf);
impl DropFixture {
    fn new() -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "t3-lane33-client-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).expect("temporary drop directory");
        Self(path)
    }
}
impl Drop for DropFixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).expect("remove drop directory");
    }
}

#[test]
fn lane_33_drop_notices_match_typescript() {
    assert_eq!(
        folder_drop_notice(false, true),
        Some(DropNotice::DesktopOnly)
    );
    assert_eq!(
        folder_drop_notice(true, false),
        Some(DropNotice::LocalDisconnected)
    );
    assert_eq!(folder_drop_notice(true, true), None);
    let ts =
        include_str!("../../../../../../apps/web/src/components/sidebar/SidebarFolderDrop.tsx");
    for notice in [
        DropNotice::DesktopOnly,
        DropNotice::LocalDisconnected,
        DropNotice::FilesNeedThread,
    ] {
        let (title, description) = notice.copy();
        assert!(ts.contains(title), "{title}");
        assert!(ts.contains(description), "{description}");
    }
}

#[test]
fn lane_33_dropped_folder_uses_the_local_project_service_without_mkdir() {
    let (mut pool, spawn, server, client) = lane_fixture();
    let temp = DropFixture::new();
    let dir = temp.0.join("Workspace");
    std::fs::create_dir(&dir).expect("create drop directory");
    let path = dir.to_str().expect("fixture path").to_owned();
    let local = EnvironmentId("local".into());
    let missing = EnvironmentId("another-environment".into());
    let service = client.add_project();
    assert!(service.desktop_drop_ready(&local));
    let offline = pool.run_until(service.open_dropped_folder(&missing, path.clone(), Os::Linux));
    assert!(matches!(offline, Err(ClientError::Disconnected)));
    assert!(server.calls("projects.mutate").is_empty());

    let wrong_os = pool.run_until(service.open_dropped_folder(&local, path.clone(), Os::Windows));
    assert_eq!(
        wrong_os
            .expect_err("reject incompatible file path")
            .to_string(),
        "The command path is for windows, but the desktop app's primary environment uses linux. Cross-platform path mapping is not supported."
    );
    assert!(server.calls("projects.mutate").is_empty());

    let release = server.defer_reply("projects.mutate");
    let (send, result) = futures::channel::oneshot::channel();
    let request_path = path.clone();
    let request_local = local.clone();
    let add = service.clone();
    spawn(
        async move {
            let _ = send.send(
                add.open_dropped_folder(&request_local, request_path, Os::Linux)
                    .await,
            );
        }
        .boxed_local(),
    );
    pool.run_until_stalled();
    let calls = server.calls("projects.mutate");
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0]["workspaceRoot"], path);
    assert_eq!(calls[0]["createWorkspaceRootIfMissing"], false);
    assert_eq!(calls[0]["title"], "Workspace");
    let mut snapshot = environment::shell(&[]);
    let project = &mut snapshot["projects"][0];
    project["id"] = calls[0]["projectId"].clone();
    project["workspaceRoot"] = json!(path);
    project["title"] = json!("Workspace");
    let mut response = project.clone();
    response["deletedAt"] = Value::Null;
    release.send(Ok(response)).expect("reply");
    snapshot["snapshotSequence"] = json!(2);
    let store = client.store();
    let generation = store.snapshot().environments[&local].session;
    store.apply_shell(
        &local,
        generation,
        vec![
            serde_json::from_value(json!({
                "kind": "snapshot", "snapshot": snapshot
            }))
            .expect("updated shell"),
        ],
    );
    let destination = pool
        .run_until(result)
        .expect("folder task")
        .expect("new project opens");
    let Destination::Draft(id) = destination else {
        panic!("new draft expected")
    };
    assert_eq!(
        client
            .draft_project_key(&id)
            .expect("opened project")
            .environment,
        local
    );
    assert_eq!(
        pool.run_until(service.open_dropped_folder(&local, path, Os::Linux))
            .expect("reuse existing"),
        Destination::Draft(id)
    );
    assert_eq!(server.calls("projects.mutate").len(), 1);
}

#[test]
fn lane_33_drop_intake_scopes_the_existing_composer_draft() {
    let (mut pool, _, _, client) = lane_fixture();
    let temp = DropFixture::new();
    let file = temp.0.join("note.txt");
    std::fs::write(&file, b"note").expect("temporary drop file");
    let url = url::Url::from_file_path(file).expect("file URI");
    let resource = resource_from_uri(url.as_str()).expect("picked resource");
    let key = ThreadKey {
        environment: EnvironmentId("local".into()),
        thread: ThreadId("same-id".into()),
    };
    let other = ThreadKey {
        environment: EnvironmentId("another-environment".into()),
        ..key.clone()
    };
    fn read_fixture(
        uri: String,
        limit: u64,
    ) -> futures::future::LocalBoxFuture<'static, Result<Vec<u8>, ClientError>> {
        async move {
            let file = url::Url::parse(&uri)
                .expect("fixture URI")
                .to_file_path()
                .expect("fixture path");
            let bytes = std::fs::read(file).expect("read temporary dropped path");
            assert!(bytes.len() as u64 <= limit);
            Ok(bytes)
        }
        .boxed_local()
    }
    assert!(matches!(
        pool.run_until(client.stage_sidebar_files(
            other.clone(),
            vec![resource.clone()],
            read_fixture
        )),
        Err(ClientError::Cancelled)
    ));
    pool.run_until(client.stage_sidebar_files(key.clone(), vec![resource], read_fixture))
        .expect("stage for row");
    let drafts = client.composer_drafts();
    let document = drafts.document();
    let document = document.borrow();
    assert_eq!(
        document["draftsByThreadKey"][drafts.thread_draft_key(&key)]["files"][0]["name"],
        "note.txt"
    );
    assert!(document["draftsByThreadKey"][drafts.thread_draft_key(&other)].is_null());
}

#[test]
fn lane_33_a_frozen_active_preview_can_be_discarded_after_clearing_its_prompt() {
    let (mut pool, _, _, client) = lane_fixture();
    let drafts = client.composer_drafts();
    pool.run_until(drafts.load()).expect("load drafts");
    seed_draft(&client, "draft-a", "Original", environment::NOW);
    let mut block = DraftBlock::default();
    let live = sidebar_drafts(&drafts.document().borrow());
    assert_eq!(block.rows(&live, Some("draft-a".into()), None).len(), 1);
    drafts
        .set_prompt_key("draft-a", String::new(), 0)
        .expect("clear draft text");
    let live = sidebar_drafts(&drafts.document().borrow());
    assert!(live.rows.is_empty());
    assert_eq!(block.rows(&live, Some("draft-a".into()), None).len(), 1);
    assert!(
        client
            .thread_actions()
            .discard_sidebar_draft("draft-a")
            .expect("discard the shown draft")
    );
    let live = sidebar_drafts(&drafts.document().borrow());
    assert!(block.rows(&live, Some("draft-a".into()), None).is_empty());

    let restored = pool
        .run_until(client.thread_actions().undo_latest_thread_action())
        .expect("restore empty session");
    assert_eq!(restored, 1);
    let document = drafts.document();
    let document = document.borrow();
    assert!(document["draftThreadsByThreadKey"]["draft-a"].is_object());
    assert!(document["draftsByThreadKey"]["draft-a"].is_null());
}

fn local_thread() -> ThreadKey {
    ThreadKey {
        environment: EnvironmentId("local".into()),
        thread: ThreadId("same-id".into()),
    }
}

fn drop_resource(path: &std::path::Path) -> crate::platform::HostResource {
    resource_from_uri(
        url::Url::from_file_path(path)
            .expect("fixture URI")
            .as_str(),
    )
    .expect("drop resource")
}

fn assert_drop_rejection(names: &[&str], expected: &str, staged_names: &[&str]) {
    use crate::platform::PlatformError;
    let (mut pool, _, _, client) = lane_fixture();
    let key = local_thread();
    let temp = DropFixture::new();
    std::fs::write(temp.0.join("good.txt"), b"ok").expect("valid file");
    std::fs::write(temp.0.join("huge.log"), [b'x'; 1025]).expect("oversized file");
    std::fs::write(temp.0.join("empty.txt"), b"").expect("empty file");
    std::fs::write(temp.0.join("vanished.txt"), b"gone by read").expect("file before staging");
    let files = names
        .iter()
        .map(|name| drop_resource(&temp.0.join(name)))
        .collect();
    let result = pool.run_until(
        client.stage_sidebar_files(key.clone(), files, |uri, limit| {
            async move {
                let path = url::Url::parse(&uri)
                    .expect("URI")
                    .to_file_path()
                    .expect("path");
                if path.ends_with("vanished.txt") {
                    std::fs::remove_file(&path).expect("remove after classification");
                }
                let bytes = std::fs::read(path)
                    .map_err(|_| PlatformError::InvalidData("fixture read failed".into()))?;
                if bytes.len() as u64 > limit {
                    return Err(PlatformError::TooLarge.into());
                }
                Ok(bytes)
            }
            .boxed_local()
        }),
    );
    assert_eq!(result.expect_err("rejection").to_string(), expected);
    assert_eq!(
        client.thread_actions().local_thread_error(&key).as_deref(),
        Some(expected)
    );
    let drafts = client.composer_drafts();
    let document = drafts.document();
    let document = document.borrow();
    let draft = &document["draftsByThreadKey"][drafts.thread_draft_key(&key)];
    let actual_names: Vec<_> = draft["files"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|file| file["name"].as_str().expect("attachment name"))
        .collect();
    assert_eq!(actual_names, staged_names);
}

#[test]
fn lane_33_drop_reports_oversize_with_the_picker_copy() {
    assert_drop_rejection(
        &["huge.log"],
        "'huge.log' exceeds the 1 KB attachment limit.",
        &[],
    );
}

#[test]
fn lane_33_drop_reports_empty_with_the_picker_copy() {
    assert_drop_rejection(
        &["empty.txt"],
        "'empty.txt' is empty or could not be read.",
        &[],
    );
}

#[test]
fn lane_33_drop_reports_a_file_that_vanishes_after_classification() {
    assert_drop_rejection(
        &["vanished.txt"],
        "'vanished.txt' is empty or could not be read.",
        &[],
    );
}

#[test]
fn lane_33_mixed_drop_keeps_valid_files_and_reports_the_last_rejection() {
    assert_drop_rejection(
        &["good.txt", "huge.log", "vanished.txt"],
        "'vanished.txt' is empty or could not be read.",
        &["good.txt"],
    );
}

#[test]
fn lane_33_successful_drop_keeps_an_error_presented_during_the_read() {
    let (mut pool, _, _, client) = lane_fixture();
    let key = local_thread();
    let temp = DropFixture::new();
    let file = temp.0.join("good.txt");
    std::fs::write(&file, b"valid").expect("drop fixture");
    let actions = client.thread_actions();
    actions.set_local_thread_error(key.clone(), "Previous error".into());
    let result = pool.run_until(client.stage_sidebar_files(
        key.clone(),
        vec![drop_resource(&file)],
        |_, _| {
            let (actions, key, file) = (actions.clone(), key.clone(), file.clone());
            async move {
                assert!(actions.local_thread_error(&key).is_none());
                actions.set_local_thread_error(key, "Could not stop the turn".into());
                Ok(std::fs::read(file).expect("read fixture"))
            }
            .boxed_local()
        },
    ));
    result.expect("valid drop");
    assert_eq!(
        actions.local_thread_error(&key).as_deref(),
        Some("Could not stop the turn")
    );
}

#[test]
fn lane_33_drop_does_not_read_beyond_one_hundred_attachments() {
    let (mut pool, _, _, client) = lane_fixture();
    let key = local_thread();
    let drafts = client.composer_drafts();
    pool.run_until(drafts.load()).expect("draft storage");
    let draft_key = drafts.thread_draft_key(&key);
    let files: Vec<_> = (0..99).map(|index| json!({
        "type":"file","id":format!("existing-{index}"),"name":format!("existing-{index}.txt"),
        "mimeType":"text/plain","sizeBytes":1,"dataUrl":"data:text/plain;base64,eA=="
    })).collect();
    drafts
        .update(|document| {
            document["draftsByThreadKey"][&draft_key]["files"] = json!(files);
            Ok(())
        })
        .expect("seed 99 unique attachments");
    let temp = DropFixture::new();
    let reads = std::cell::Cell::new(0);
    let result = pool.run_until(client.stage_sidebar_files(
        key,
        vec![
            drop_resource(&temp.0.join("hundredth.txt")),
            drop_resource(&temp.0.join("overflow.txt")),
        ],
        |_, _| {
            reads.set(reads.get() + 1);
            async { Ok(b"x".to_vec()) }.boxed_local()
        },
    ));
    assert_eq!(reads.get(), 1, "the overflowing file must never be read");
    assert_eq!(
        drafts.document().borrow()["draftsByThreadKey"][draft_key]["files"]
            .as_array()
            .expect("file list")
            .len(),
        100
    );
    assert_eq!(
        result.expect_err("attachment cap").to_string(),
        "You can attach up to 100 files per message."
    );
}

#[test]
fn lane_33_draft_projection_orders_dates_and_counts_file_only_previews() {
    let document = json!({
        "draftThreadsByThreadKey": {
            "a-older": {"environmentId":"local","projectId":"project","createdAt":"2026-06-20T00:00:00Z"},
            "z-newer": {"environmentId":"local","projectId":"project","createdAt":"2026-06-21T00:00:00Z"}
        },
        "draftsByThreadKey": {
            "a-older": {"prompt":"Earlier"},
            "z-newer": {"files":[{"id":"file-1"},{"id":"file-2"}]}
        }
    });
    let live = sidebar_drafts(&document);
    assert_eq!(
        live.rows
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        ["z-newer", "a-older"]
    );
    assert_eq!(live.rows[0].preview, DraftPreview::Attachments(2));
    let visible = DraftBlock::default().rows(&live, Some("z-newer".into()), None);
    assert_eq!(
        visible
            .iter()
            .map(|row| row.id.as_str())
            .collect::<Vec<_>>(),
        ["z-newer", "a-older"],
        "freezing the active draft must preserve its place in the date order"
    );
}

#[test]
fn lane_33_undo_preserves_a_replacement_project_mapping() {
    let (mut pool, _, _, client) = lane_fixture();
    let drafts = client.composer_drafts();
    pool.run_until(drafts.load()).expect("draft storage");
    seed_draft(&client, "draft-a", "Old", environment::NOW);
    seed_draft(&client, "draft-b", "New", environment::NOW);
    let actions = client.thread_actions();
    assert!(actions.discard_sidebar_draft("draft-a").expect("discard"));
    drafts
        .update(|document| {
            document["logicalProjectDraftThreadKeyByLogicalProjectKey"]["draft-a"] =
                json!("draft-b");
            Ok(())
        })
        .expect("replace mapping while Undo is available");
    assert_eq!(
        pool.run_until(actions.undo_latest_thread_action())
            .expect("undo"),
        1
    );
    assert_eq!(drafts.view_key("draft-a").prompt.as_ref(), "Old");
    assert_eq!(
        drafts.document().borrow()["logicalProjectDraftThreadKeyByLogicalProjectKey"]["draft-a"],
        "draft-b"
    );
}

#[test]
fn lane_33_folder_drop_refuses_a_connected_non_loopback_route() {
    let (mut pool, _, server, client) = lane_fixture_at("https://remote.localhost:5181", &[]);
    let local = EnvironmentId("local".into());
    let connection = client.client(&local).expect("live route");
    assert!(
        connection.session().is_some(),
        "the fake transport is connected"
    );
    assert!(client.store().shared_shell(&local).is_some());
    let add = client.add_project();
    assert!(!add.desktop_drop_ready(&local));
    let temp = DropFixture::new();
    let result = pool.run_until(add.open_dropped_folder(
        &local,
        temp.0.to_str().expect("fixture path").into(),
        Os::Linux,
    ));
    assert!(matches!(result, Err(ClientError::Disconnected)));
    assert!(server.calls("projects.mutate").is_empty());
}

fn archived_folder(client: &ClientRuntime<EnvironmentPlatform>, path: &str) -> Value {
    let mut snapshot = environment::shell(&[]);
    snapshot["snapshotSequence"] = json!(2);
    snapshot["projects"][0]["workspaceRoot"] = json!(path);
    snapshot["projects"][0]["archivedAt"] = json!(environment::NOW);
    let store = client.store();
    let local = EnvironmentId("local".into());
    let generation = store.snapshot().environments[&local].session;
    store.apply_shell(
        &local,
        generation,
        vec![
            serde_json::from_value(json!({"kind":"snapshot","snapshot":snapshot}))
                .expect("archived project"),
        ],
    );
    snapshot
}

#[test]
fn lane_33_folder_drop_reports_failed_unarchive_and_still_opens_project() {
    let (mut pool, _, server, client) = lane_fixture();
    let temp = DropFixture::new();
    let path = temp.0.to_str().expect("fixture path");
    archived_folder(&client, path);
    server.reply(
        "projects.mutate",
        Err(json!({"_tag":"ProjectMutationError","commandId":"failed-unarchive","message":"disk is read-only"})),
    );
    let add = client.add_project();
    let result = pool.run_until(add.open_dropped_folder(
        &EnvironmentId("local".into()),
        path.into(),
        Os::Linux,
    ));
    let calls = server.calls("projects.mutate");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["type"], "project.update");
    assert_eq!(calls[0]["archived"], false);
    let Destination::Draft(id) = result.expect("open even when unarchive fails") else {
        panic!("expected a draft");
    };
    assert_eq!(
        client
            .draft_project_key(&id)
            .expect("opened project")
            .project,
        ProjectId("project".into())
    );
    let notices = add.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].title, "Failed to unarchive project");
    assert_eq!(notices[0].description, "disk is read-only");
    use crate::navigation::new_thread::{NewThreadView, Target};
    let view = pool.run_until(client.new_threads().resolve(&Target::Draft(id)));
    let NewThreadView::Draft(view) = view.expect("resolve opened draft") else {
        panic!("expected the draft composer");
    };
    assert_eq!(view.project_title, "Project");
    assert_eq!(view.disabled_reason, None);
    assert!(
        view.projects
            .iter()
            .all(|project| project.title != "Project")
    );
}

#[test]
fn lane_33_folder_drop_rechecks_session_after_unarchive() {
    let (mut pool, spawn, server, client) = lane_fixture();
    let temp = DropFixture::new();
    let path = temp.0.to_str().expect("fixture path").to_owned();
    let snapshot = archived_folder(&client, &path);
    let local = EnvironmentId("local".into());
    let release = server.defer_reply("projects.mutate");
    let (send, result) = futures::channel::oneshot::channel();
    let add = client.add_project();
    let opening = add.clone();
    let target = local.clone();
    spawn(
        async move {
            let _ = send.send(opening.open_dropped_folder(&target, path, Os::Linux).await);
        }
        .boxed_local(),
    );
    pool.run_until_stalled();
    assert_eq!(server.calls("projects.mutate").len(), 1);
    let store = client.store();
    let generation = store.begin_session(local.clone());
    store.apply_shell(
        &local,
        generation,
        vec![
            serde_json::from_value(json!({"kind":"snapshot","snapshot":snapshot}))
                .expect("replacement shell"),
        ],
    );
    assert!(
        add.desktop_drop_ready(&local),
        "the replacement still has the same connected route, shell, and config"
    );
    let mut project = snapshot["projects"][0].clone();
    project["archivedAt"] = Value::Null;
    project["deletedAt"] = Value::Null;
    release
        .send(Ok(project))
        .expect("old unarchive acknowledgement");
    let result = pool.run_until(result).expect("drop result");
    assert!(
        matches!(result, Err(ClientError::SessionChanged)),
        "{result:?}"
    );
    assert!(
        add.notices().is_empty(),
        "the stale unarchive does not report an error in the replacement session"
    );
}
