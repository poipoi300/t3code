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
    let mut pool = LocalPool::new();
    let spawner = pool.spawner();
    let spawn: Spawner = Rc::new(move |future| spawner.spawn_local(future).expect("spawn fixture"));
    let server = FakeEnvironment::at_origin("local", "http://localhost:5181", spawn.clone());
    server.set_shell(environment::shell(&[("same-id", "Local thread")]));
    server.set_permissions(&[
        "orchestration:read",
        "orchestration:operate",
        "filesystem:read",
    ]);
    server.register("projects.mutate", CallKind::Unary);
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
