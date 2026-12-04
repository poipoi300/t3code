use super::DropZone;
use crate::{
    runtime::{Rt, host::Choice, tasks::TaskOwner},
    screens::sidebar::row::{FolderDropOutcome, RowThreadActions},
    state::nav::{Navigator, Route},
};
use futures::{FutureExt, StreamExt, future::LocalBoxFuture};
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::json;
use std::{path::PathBuf, rc::Rc, sync::Mutex};
use t3_client::{
    ClientError, ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::{
        CallKind,
        environment::{self, EnvironmentPlatform, FakeEnvironment},
    },
    types::{EnvironmentId, ThreadKey},
};
use t3_contracts::{
    environment::ExecutionEnvironmentPlatformOs, orchestration_v2::OrchestrationV2CreationSource,
};

static LOCK: Mutex<()> = Mutex::new(());

struct DropFolder(PathBuf);

impl DropFolder {
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("t3-sidebar-unarchive-{}", std::process::id()));
        std::fs::create_dir(&path).expect("temporary drop folder");
        Self(path)
    }
}

impl Drop for DropFolder {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).expect("remove temporary drop folder");
    }
}

// Supply the desktop identity without reading the real desktop's state directory.
struct LocalDropActions(ClientRuntime<EnvironmentPlatform>);

impl RowThreadActions for LocalDropActions {
    fn menu(&self, _: &ThreadKey) -> super::super::actions::ThreadActionMenu {
        unreachable!("folder drop fixture has no thread rows")
    }

    fn perform(&self, _: ThreadKey, _: String) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        unreachable!("folder drop fixture has no thread rows")
    }

    fn rename(&self, _: ThreadKey, _: String) -> LocalBoxFuture<'static, Result<(), ClientError>> {
        unreachable!("folder drop fixture has no thread rows")
    }

    fn desktop_drop_environment(&self) -> LocalBoxFuture<'static, Option<EnvironmentId>> {
        async { Some(EnvironmentId("local".into())) }.boxed_local()
    }

    fn desktop_drop_ready(&self, environment: &EnvironmentId) -> bool {
        self.0.desktop_drop_ready(environment)
    }

    fn add_dropped_folder(
        &self,
        environment: EnvironmentId,
        path: String,
        os: ExecutionEnvironmentPlatformOs,
    ) -> LocalBoxFuture<'static, FolderDropOutcome> {
        self.0.add_dropped_folder(environment, path, os)
    }
}

#[derive(Clone, PartialEq, Props)]
struct FixtureProps {
    workspace: String,
}

#[component]
fn FolderDropFixture(props: FixtureProps) -> impl IntoElement {
    crate::theme::install(&Default::default());
    let tasks = TaskOwner::here();
    let spawner: Spawner = Rc::new(move |future| tasks.spawn(future));
    let server = FakeEnvironment::at_origin("local", "http://localhost:5181", spawner.clone());
    let mut shell = environment::shell(&[]);
    shell["projects"][0]["workspaceRoot"] = json!(props.workspace);
    shell["projects"][0]["archivedAt"] = json!(environment::NOW);
    server.set_shell(shell);
    server.set_permissions(&[
        "orchestration:read",
        "orchestration:operate",
        "filesystem:read",
    ]);
    server.register("projects.mutate", CallKind::Unary);
    server.edit_config(|config| config["environment"]["platform"]["os"] = json!("linux"));
    server.reply(
        "projects.mutate",
        Err(json!({"_tag":"ProjectMutationError","commandId":"unarchive","message":"disk is read-only"})),
    );
    let store = ClientStore::default();
    provide_context(Rt::new(
        store.clone(),
        Rc::new(crate::runtime::backend::Unavailable(
            "folder drop fixture".into(),
        )),
        Choice::Demo,
    ));
    let local = EnvironmentId("local".into());
    let mut changes = store.subscribe_environment(&local);
    let client = ClientRuntime::new(
        server.platform(),
        store,
        OrchestrationV2CreationSource::Web,
        spawner,
    );
    let actions = Rc::new(LocalDropActions(client.clone()));
    let ready = signal(false);
    tasks.spawn(async move {
        client.pair(server.pairing()).await.expect("connect fake");
        while changes.next().await.is_some() {
            if client.add_project().desktop_drop_ready(&local) {
                ready.set(true);
                break;
            }
        }
    });
    let nav = Navigator::new(Route::Home);
    let zone = DropZone::new(Some(actions), tasks);
    crate::ui::toast::toast_provider(
        view()
            .w_full()
            .h_full()
            .child(zone.area(text(|| "Drop a folder"), nav))
            .child(when(move || ready.get(), || text(|| "Folder drop ready")))
            .child(when(
                move || matches!(nav.top(), Route::Draft(id) if !id.is_empty()),
                || text(|| "Project draft opened"),
            )),
        crate::ui::toast::Position::BottomRight,
    )
}

#[test]
fn lane_33_folder_drop_toasts_failed_unarchive_and_opens_the_draft() {
    let _lock = LOCK.lock().expect("mount lock");
    let folder = DropFolder::new();
    let workspace = folder.0.to_str().expect("UTF-8 fixture path").to_owned();
    let uri = format!("file://{workspace}");
    let mut config = EngineConfig {
        ui_sets: crate::registries(),
        viewport: size(px(1280.0), px(800.0)),
        ..EngineConfig::new(Root::new::<FolderDropFixture>(move || FixtureProps {
            workspace: workspace.clone(),
        }))
    };
    config.environment.os = nsh_core::platform::Os::Linux;
    config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    let mut app = Headless::start(config).expect("mount folder drop");
    app.wait_for("Folder drop ready")
        .expect("ready loopback server");
    app.wait_for("id:sidebar-folder-drop")
        .expect("mounted drop zone");
    app.drop_files("id:sidebar-folder-drop", vec![uri])
        .expect("drop the archived project's folder");
    app.wait_for("Project draft opened")
        .expect("draft navigation");
    app.wait_for("Failed to unarchive project")
        .expect("unarchive toast");
    app.wait_for("disk is read-only")
        .expect("unarchive error detail");
    assert!(
        app.screen()
            .texts()
            .iter()
            .all(|text| !text.starts_with("Could not add")),
        "the drop itself succeeded"
    );
}
