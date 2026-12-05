use super::*;
use crate::{
    runtime::{Rt, host::Choice},
    ui::toast::{Position, toast_provider},
};
use nsh_engine::{EngineConfig, Root};
use nsh_testing::{Headless, WAIT};
use serde_json::{Value as Json, json};
use std::{cell::Cell, sync::Mutex};
use t3_client::{
    ClientStore,
    composition::Spawner,
    testing::{
        CallKind,
        environment::{FakeEnvironment, NOW, projection, shell},
    },
    types::EnvironmentId,
};
use t3_contracts::{
    base_schemas::NodeId,
    orchestration_v2::{
        OrchestrationV2CreationSource, OrchestrationV2Subagent, OrchestrationV2TurnItemStatus,
    },
    orchestration_v2_id_table::IdOrIndex,
    wire::WireDateTime,
};

static FIXTURE: Mutex<()> = Mutex::new(());
const PARENT_INPUT: &str = "id:composer-editor";
const CHILD_INPUT: &str = "label:Side chat message";
const OUTSIDE_INPUT: &str = "label:Outside side chat";
const TITLES: &str = "orchestration.getThreadTitles";
const WRITE: &str = "orchestration.dispatchCommand";
const SOURCE: &str = "Compare the lineage tooltip against a title that the row truncates";
const SIDE: &str = "Side chat question with a title that the side chat row truncates";
const REMOTE: &str = "Parent task delegated from another machine that has a long description";
const REMOTE_AGENT: &str = "Investigate a remote subagent issue across linked environments";
const MACHINE: &str = "Remote VM with a long machine name in the office";

fn key(environment: &str, thread: &str) -> ThreadKey {
    ThreadKey {
        environment: EnvironmentId(environment.into()),
        thread: ThreadId(thread.into()),
    }
}
fn sample(lines: &str) -> Json {
    serde_json::from_str(lines.lines().next().expect("sample line")).expect("fixture")
}
fn agent(remote: bool) -> Json {
    let mut a = json!({"id":"agent","threadId":"fork","runId":null,"parentNodeId":"parent","origin":"app_owned","createdBy":"agent","driver":"codex",
        "providerInstanceId":"codex","providerThreadId":null,"childThreadId":"omitted-child","nativeTaskRef":null,"prompt":"Inspect the change","title":"Idle child",
        "model":null,"status":"completed","result":null,"startedAt":null,"completedAt":NOW,"updatedAt":NOW});
    if remote {
        a["id"] = json!("remote-agent");
        a["childThreadId"] = Json::Null;
        a["title"] = json!(format!("Subagent: {REMOTE_AGENT}"));
        a["remoteChild"] = json!({"environmentId":"remote","threadId":"agent","label":MACHINE});
    }
    a
}

fn edit_workflow_agents(store: &ClientStore, edit: impl FnOnce(&mut Vec<OrchestrationV2Subagent>)) {
    let key = key("local", "fork");
    let session = store.snapshot().environments[&key.environment].session;
    store.update_thread(&key, session, |state| {
        let projection = Rc::make_mut(state.projection.as_mut().expect("fork projection"));
        edit(&mut projection.subagents);
        state.sequence += 1;
        true
    });
}

fn workflow_update_keys(store: &ClientStore) {
    let store_for_progress = store.clone();
    on_key("ctrl+alt+f1", move |_| {
        edit_workflow_agents(&store_for_progress, |agents| {
            workflow_coordinator(agents).progress = Some(Some("Workflow progress updated".into()));
        });
    });
    let store_for_model = store.clone();
    on_key("ctrl+alt+f2", move |_| {
        edit_workflow_agents(&store_for_model, |agents| {
            let coordinator = workflow_coordinator(agents);
            coordinator.model = Some("renamed-model".into());
            if let Some(Some(selection)) = &mut coordinator.model_selection {
                selection.model = "renamed-model".into();
            }
        });
    });
    let store_for_completion = store.clone();
    on_key("ctrl+alt+f3", move |_| {
        edit_workflow_agents(&store_for_completion, |agents| {
            for agent in agents.iter_mut().filter(|agent| {
                agent.status == OrchestrationV2TurnItemStatus::Running
                    || agent.status == OrchestrationV2TurnItemStatus::Waiting
            }) {
                agent.status = OrchestrationV2TurnItemStatus::Completed;
                agent.completed_at = Some(WireDateTime(NOW.into()));
                agent.result = Some("Final verdict".into());
            }
        });
    });
    let store_for_second_agent = store.clone();
    on_key("ctrl+alt+f4", move |_| {
        edit_workflow_agents(&store_for_second_agent, |agents| {
            let mut second = workflow_coordinator(agents).clone();
            second.id = IdOrIndex::Id(NodeId("second-agent".into()));
            second.child_thread_id = Some(IdOrIndex::Id(ThreadId("second-child".into())));
            let workflow = second
                .workflow
                .as_mut()
                .and_then(Option::as_mut)
                .expect("second workflow");
            workflow.name = Some(Some(t3_contracts::base_schemas::TrimmedNonEmptyString(
                "Second workflow".into(),
            )));
            workflow.agents.clear();
            workflow.phases.clear();
            agents.push(second);
        });
        let environment = EnvironmentId("local".into());
        let session = store_for_second_agent.snapshot().environments[&environment].session;
        store_for_second_agent.update_shell(&environment, session, |shell| {
            let shell = Rc::make_mut(shell.snapshot.as_mut().expect("shell"));
            let mut child = shell
                .threads
                .iter()
                .find(|row| row.id.0 == "active-child")
                .expect("coordinator child")
                .clone();
            child.id = ThreadId("second-child".into());
            shell.threads.push(child);
            true
        });
    });
    let store_for_reorder = store.clone();
    on_key("ctrl+alt+f5", move |_| {
        let environment = EnvironmentId("local".into());
        let session = store_for_reorder.snapshot().environments[&environment].session;
        store_for_reorder.update_shell(&environment, session, |shell| {
            let shell = Rc::make_mut(shell.snapshot.as_mut().expect("shell"));
            for thread in &mut shell.threads {
                match thread.id.0.as_str() {
                    "active-child" => {
                        thread.created_at = WireDateTime("2025-01-01T00:00:00Z".into())
                    }
                    "second-child" => {
                        thread.created_at = WireDateTime("2026-01-01T00:00:00Z".into())
                    }
                    _ => {}
                }
            }
            true
        });
    });
    let store_for_waiting = store.clone();
    on_key("ctrl+alt+f6", move |_| {
        edit_workflow_agents(&store_for_waiting, |agents| {
            workflow_coordinator(agents).status = OrchestrationV2TurnItemStatus::Waiting;
        });
    });
}

fn workflow_coordinator(agents: &mut [OrchestrationV2Subagent]) -> &mut OrchestrationV2Subagent {
    agents
        .iter_mut()
        .find(|agent| matches!(&agent.id, IdOrIndex::Id(id) if id.0 == "active-agent"))
        .expect("coordinator")
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PropEnum)]
enum Scenario {
    #[default]
    Ready,
    ActiveAgent,
    DelayedAgentStop,
    FailedAgent,
    ReadOnlyWorkflow,
    ReadOnlyAgent,
    DelayedWorkflowStop,
    Workflow,
    WorkflowPhases,
    ManyAgents,
    PermissionShortcut,
    ProviderSubagentBar,
    ArchivedProviderSubagent,
    AppSubagentComposer,
    ProviderCreatedThread,
    HiddenRelations,
    AttachmentDraft,
    AttachmentSend,
    AttachmentReconnect,
    ManagedPermissions,
    Delegated,
    DelayedMerge,
    ReconnectDraft,
    RetainedClose,
    RunningChild,
    ManyChats,
    DeletedParent,
    UnreadableParent,
    DelayedParent,
    OfflineMachine,
    RejectFirstCommand,
    LostButtonFork,
    LostSideMessage,
    LoadedRemoteParent,
    ReadOnly,
    CollidingIds,
    UncertainSlash,
    ModifierEnter,
    StaleSubscriptions,
    RemovedRemoteParent,
    PendingForks,
    UncertainMessage,
    DelayedRejection,
    TabMetadata,
    FinishedChild,
    RealComposer,
    RefusedMessage,
    SlashOk,
    SlashFlip,
    EditedSlash,
    DroppedSlash,
    RefusedSlash,
}
use Scenario::*;

#[derive(Clone, PartialEq, Props)]
struct FixtureProps {
    case: Scenario,
}
#[component]
fn LineageFixture(props: FixtureProps) -> impl IntoElement {
    crate::theme::install(&Default::default());
    crate::state::clock::start();
    let owner = TaskOwner::here();
    let spawn: Spawner = Rc::new(move |future| owner.spawn(future));
    let local = FakeEnvironment::new("local", spawn.clone());
    local.edit_config(|cfg| cfg["environment"]["capabilities"]["sideChats"] = json!(true));
    if props.case == WorkflowPhases {
        local.edit_config(|config| {
            let mut provider = sample(include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"), "/../../fixtures/samples/ServerProvider.jsonl"
            )));
            provider["instanceId"] = json!("claude-review");
            provider["driver"] = json!("claudeAgent");
            provider["displayName"] = json!("Review Claude");
            provider["accentColor"] = json!("#7755ff");
            provider["models"] = json!([
                {"slug":"coordinator-model","name":"Coordinator model","isCustom":false,"capabilities":null},
                {"slug":"inspector-model","name":"Inspector model","isCustom":false,"capabilities":null}
            ]);
            config["providers"].as_array_mut().expect("providers").push(provider);
        });
    }
    let remote = FakeEnvironment::at_origin("remote", "https://remote.test", spawn.clone());
    if props.case == LoadedRemoteParent {
        remote.set_shell(shell(&[("parent", "Live remote title")]));
    }
    if props.case == PendingForks {
        remote.set_shell(shell(&[("fork", "Remote fork")]));
        remote.edit_config(|c| c["environment"]["capabilities"]["sideChats"] = json!(true));
    }
    if matches!(
        props.case,
        Workflow | WorkflowPhases | ReadOnlyWorkflow | DelayedWorkflowStop
    ) {
        local.register("orchestration.stopWorkflow", CallKind::Unary);
        if props.case != DelayedWorkflowStop {
            local.reply("orchestration.stopWorkflow", Ok(Json::Null));
        }
    }
    if props.case == ActiveAgent {
        local.register("orchestration.getThreadProjection", CallKind::Unary);
        local.reply(
            "orchestration.getThreadProjection",
            Ok(projection(
                "active-child",
                "Review Agent",
                json!([]),
                json!([]),
            )),
        );
    }
    if matches!(props.case, DelayedAgentStop | DelayedWorkflowStop) {
        let method = if props.case == DelayedAgentStop {
            WRITE
        } else {
            "orchestration.stopWorkflow"
        };
        let held = std::cell::RefCell::new(Some(local.defer_reply(method)));
        on_key("ctrl+f2", move |_| {
            if let Some(send) = held.borrow_mut().take() {
                let _ = send.send(Ok(if method == WRITE {
                    json!({"sequence": 1})
                } else {
                    Json::Null
                }));
            }
        });
    }
    if props.case == AttachmentReconnect {
        local.register("assets.createUrl", CallKind::Unary);
        local.reply(
            "assets.createUrl",
            Ok(json!({"relativeUrl":"/api/assets/photo","expiresAt":1})),
        );
        let held = std::cell::RefCell::new(Some(local.defer_reply("assets.createUrl")));
        on_key("ctrl+f2", move |_| {
            if let Some(send) = held.borrow_mut().take() {
                let _ = send.send(Ok(json!({"relativeUrl":"/api/assets/photo","expiresAt":1})));
            }
        });
    }
    if props.case == ManagedPermissions {
        local.edit_config(|config| {
            config["managedPolicy"] = json!({
                "organization":"Acme","lockedSettings":[],
                "limits":{"maxRuntimeMode":"approval-required"}
            });
        });
    }
    if props.case == AttachmentSend {
        local.register("assets.createUrl", CallKind::Unary);
        for _ in 0..2 {
            local.reply(
                "assets.createUrl",
                Ok(json!({"relativeUrl":"/api/assets/photo","expiresAt":1})),
            );
        }
    }
    if props.case == AttachmentDraft {
        let platform = local.platform().fake;
        on_key("shift+f5", move |_| {
            platform.push_host(Ok(t3_client::platform::HostReply::Bytes(
                b"dropped".to_vec(),
            )));
        });
        local.edit_config(|config| {
            config["environment"]["capabilities"]["fileAttachments"] = json!({"maxUploadBytes":4096});
            config["providers"] = json!([{
                "instanceId":"codex","driver":"codex","enabled":true,"installed":true,"version":null,
                "status":"ready","auth":{"status":"authenticated"},"checkedAt":"","models":[
                    {"slug":"gpt-5.4","name":"GPT 5.4","isCustom":false,"capabilities":null},
                    {"slug":"picked-model","name":"Picked model","isCustom":false,"capabilities":null}
                ],"slashCommands":[],"skills":[]
            }]);
        });
    }
    if matches!(props.case, ReadOnly | ReadOnlyWorkflow | ReadOnlyAgent) {
        local.set_permissions(&["orchestration:read"]);
    }
    for env in [&local, &remote] {
        env.register(TITLES, CallKind::Unary);
    }
    let origin = key("local", "fork");
    let nav = Navigator::new(Route::Thread(origin.clone()));
    provide_context(nav);
    let linked = if matches!(
        props.case,
        Delegated
            | DeletedParent
            | UnreadableParent
            | DelayedParent
            | OfflineMachine
            | LoadedRemoteParent
            | RemovedRemoteParent
    ) {
        json!({"environmentId":"remote","threadId":"parent","title":REMOTE})
    } else {
        Json::Null
    };
    let mut rows = shell(&[
        ("fork", "Fork"),
        ("source", SOURCE),
        ("side", SIDE),
        ("parent", "Wrong machine"),
        ("other", "Other"),
    ]);
    let fork =
        json!({"rootThreadId":"source","parentThreadId":"source","relationshipToParent":"fork"});
    let side = json!({"rootThreadId":"source","parentThreadId":"fork","relationshipToParent":"fork","sideChat":true});
    if props.case == CollidingIds {
        let mut peer_rows = shell(&[
            ("fork", "Remote fork"),
            ("side", "Remote child with the same ID"),
        ]);
        peer_rows["threads"][1]["lineage"] = side.clone();
        remote.set_shell(peer_rows);
        let mut peer_child = projection(
            "side",
            "Remote child with the same ID",
            json!([]),
            json!([]),
        );
        peer_child["thread"]["lineage"] = side.clone();
        remote.set_thread("side", peer_child);
    }
    rows["threads"][0]["delegatedFrom"] = linked.clone();
    rows["threads"][0]["lineage"] = fork.clone();
    rows["threads"][2]["lineage"] = side.clone();
    let mut archived = rows["threads"][1].clone();
    archived["id"] = json!("archived");
    archived["title"] = json!("Old archived title");
    archived["archivedAt"] = json!(NOW);
    archived["lineage"] =
        json!({"rootThreadId":"fork","parentThreadId":"fork","relationshipToParent":"fork"});
    rows["archivedThreads"] = json!([archived]);
    if props.case == ManyChats {
        for n in 2..=20 {
            let mut row = rows["threads"][2].clone();
            row["id"] = json!(format!("side-{n:02}"));
            row["title"] = json!(format!("Side chat {n:02}"));
            rows["threads"].as_array_mut().expect("threads").push(row);
        }
    }
    if props.case == HiddenRelations {
        local.edit_config(|config| {
            config["settings"]["hideTaggedThreads"] = json!(true);
            config["settings"]["hiddenThreadTags"] = json!(["private"]);
        });
        rows["threads"][1]["tags"] = json!(["private"]);
    }
    if props.case == DelayedAgentStop {
        let mut child_row = rows["threads"][1].clone();
        child_row["id"] = json!("active-child");
        child_row["title"] = json!("Subagent: /root/review_agent");
        child_row["lineage"] = json!({"rootThreadId":"fork","parentThreadId":"fork","relationshipToParent":"subagent"});
        child_row["activeRunId"] = json!("child-run");
        child_row["status"] = json!("running");
        rows["threads"]
            .as_array_mut()
            .expect("threads")
            .push(child_row);
    }
    if matches!(
        props.case,
        ProviderSubagentBar | ArchivedProviderSubagent | AppSubagentComposer
    ) {
        rows["threads"][0]["lineage"] = json!({"rootThreadId":"source","parentThreadId":"source","relationshipToParent":"subagent"});
    }
    if matches!(
        props.case,
        ProviderSubagentBar | ArchivedProviderSubagent | ProviderCreatedThread
    ) {
        rows["threads"][0]["creationSource"] = json!("provider");
    }
    if props.case == ArchivedProviderSubagent {
        let mut native = rows["threads"].as_array_mut().expect("threads").remove(0);
        native["archivedAt"] = json!(NOW);
        rows["archivedThreads"]
            .as_array_mut()
            .expect("archived threads")
            .push(native);
    }
    if props.case == WorkflowPhases {
        let mut child = rows["threads"][1].clone();
        child["id"] = json!("active-child");
        child["title"] = json!("Coordinator child");
        child["branch"] = json!("review-worktree-branch");
        child["worktreePath"] = json!("/workspace/review-child");
        child["lineage"] = json!({"rootThreadId":"fork","parentThreadId":"fork","relationshipToParent":"subagent"});
        rows["threads"].as_array_mut().expect("threads").push(child);
    }
    let mut running_agents = Vec::new();
    if props.case == ManyAgents {
        for number in 1..=19 {
            let child_id = format!("agent-child-{number:02}");
            let title = format!("Active agent {number:02}");
            let mut child = rows["threads"][1].clone();
            child["id"] = json!(child_id);
            child["title"] = json!(title);
            child["status"] = json!("running");
            child["lineage"] = json!({"rootThreadId":"fork","parentThreadId":"fork","relationshipToParent":"subagent"});
            rows["threads"].as_array_mut().expect("threads").push(child);
            let mut running = agent(false);
            running["id"] = json!(format!("running-agent-{number:02}"));
            running["childThreadId"] = json!(child_id);
            running["title"] = json!(title);
            running["status"] = json!("running");
            running["startedAt"] = json!(NOW);
            running["completedAt"] = Json::Null;
            running_agents.push(running);
        }
    }
    local.set_shell(rows);
    let mut detail = projection("fork", "Fork", json!([]), json!([]));
    detail["thread"]["lineage"] = fork;
    if matches!(
        props.case,
        ProviderSubagentBar | ArchivedProviderSubagent | AppSubagentComposer
    ) {
        detail["thread"]["lineage"] = json!({"rootThreadId":"source","parentThreadId":"source","relationshipToParent":"subagent"});
    }
    if matches!(
        props.case,
        ProviderSubagentBar | ArchivedProviderSubagent | ProviderCreatedThread
    ) {
        detail["thread"]["creationSource"] = json!("provider");
    }
    if props.case == ProviderSubagentBar {
        detail["nodes"] = json!([{"id":"root","threadId":"fork","runId":null,"parentNodeId":null,"rootNodeId":"root","kind":"root_turn","status":"running","countsForRun":false,"providerThreadId":null,"providerTurnId":null,"nativeItemRef":null,"runtimeRequestId":null,"checkpointScopeId":null,"startedAt":NOW,"completedAt":null}]);
    }
    detail["thread"]["delegatedFrom"] = linked;
    detail["subagents"] = json!([agent(false), agent(true)]);
    detail["subagents"]
        .as_array_mut()
        .expect("agents")
        .extend(running_agents);
    let mut run = sample(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/samples/OrchestrationV2Run.jsonl"
    )));
    run["id"] = json!("outcome");
    run["threadId"] = json!("fork");
    run["ordinal"] = json!(1);
    run["status"] = json!("completed");
    detail["runs"] = json!([run]);
    if matches!(
        props.case,
        ActiveAgent
            | ReadOnlyAgent
            | DelayedAgentStop
            | FailedAgent
            | Workflow
            | WorkflowPhases
            | ReadOnlyWorkflow
            | DelayedWorkflowStop
    ) {
        let mut active = agent(false);
        active["id"] = json!("active-agent");
        active["runId"] = json!("outcome");
        active["childThreadId"] = json!("active-child");
        active["title"] = json!("Subagent: /root/review_agent");
        active["status"] = json!("running");
        active["startedAt"] = json!(NOW);
        active["completedAt"] = Json::Null;
        if props.case == FailedAgent {
            active["status"] = json!("failed");
            active["startedAt"] = json!("2026-02-03T04:05:00.000Z");
            active["completedAt"] = json!("2026-02-03T04:05:42.000Z");
        }
        if matches!(
            props.case,
            Workflow | WorkflowPhases | ReadOnlyWorkflow | DelayedWorkflowStop
        ) {
            active["origin"] = json!("provider_native");
            active["driver"] = json!("claudeAgent");
            active["workflow"] = json!({"name":"Review workflow", "phases":[], "agents":[]});
            if props.case == WorkflowPhases {
                let start = t3_client::time::epoch_ms(NOW).expect("fixture time");
                active["workflow"]["phases"] = json!([
                    {"index":0,"title":"Inspect"}, {"index":1,"title":"Summarize"}, {"index":2,"title":"Unused"}
                ]);
                active["providerInstanceId"] = json!("claude-review");
                active["model"] = json!("coordinator-model");
                active["modelSelection"] = json!({
                    "instanceId":"claude-review","model":"coordinator-model",
                    "options":[{"id":"effort","value":"low"}]
                });
                active["progress"] = json!("Inspecting the changes");
                active["workflow"]["agents"] = json!([
                    {"index":0,"label":"Inspector","state":"running","phaseIndex":0,"childThreadId":"other","startedAt":start,"model":"inspector-model","effort":"high","prompt":"Check the API","result":"Partial findings"},
                    {"index":1,"label":"Waiting member","state":"queued","phaseIndex":0,"model":"waiting-model","prompt":"Pending handoff"},
                    {"index":2,"label":"Summarizer","state":"completed","phaseIndex":1,"startedAt":start,"completedAt":start + 1000,"model":"summary-model","result":"Summary delivered","prompt":"Summarize the API"}
                ]);
            }
        }
        detail["subagents"]
            .as_array_mut()
            .expect("agents")
            .push(active);
    }
    let mut session = sample(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../fixtures/samples/OrchestrationV2ProviderSession.jsonl"
    )));
    session["id"] = json!("session");
    session["status"] = json!("ready");
    detail["providerSessions"] = json!([session]);
    detail["contextTransfers"] = ["deleted", "unloaded", "archived"]
        .map(|id| {
            let mut value = sample(include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../fixtures/samples/OrchestrationV2ContextTransfer.jsonl"
            )));
            value["id"] = json!(id);
            value["sourceThreadId"] = json!("fork");
            value["targetThreadId"] = json!(id);
            value
        })
        .into();
    local.set_thread("fork", detail);
    let mut child = projection("side", SIDE, json!([]), json!([]));
    child["thread"]["lineage"] = side;
    if matches!(props.case, FinishedChild | RunningChild) {
        let mut r = run.clone();
        r["id"] = json!("side-run");
        r["threadId"] = json!("side");
        r["ordinal"] = json!(1);
        r["status"] = json!(if props.case == RunningChild {
            "running"
        } else {
            "completed"
        });
        child["runs"] = json!([r]);
    }
    local.set_thread("side", child.clone());
    let stream = Rc::new(std::cell::RefCell::new(None));
    let output = stream.clone();
    let wire = local.clone();
    on_key("f10", move |_| {
        *output.borrow_mut() = Some(wire.stream_updates("orchestration.subscribeThread"));
    });
    let seq = Cell::new(0);
    on_key("f3", move |_| {
        let sequence = seq.get() + 1;
        seq.set(sequence);
        let message = format!("Child streamed response {sequence}");
        let answer = json!({"id":"assistant-item","type":"assistant_message","threadId":"side","runId":"run","nodeId":null,
            "providerThreadId":"pt","providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":2,
            "status":"completed","title":null,"startedAt":NOW,"completedAt":NOW,"updatedAt":NOW,
            "messageId":"answer","text":message,"streaming":false});
        let mut frame = child.clone();
        frame["turnItems"] = json!([answer]);
        frame["visibleTurnItems"] = json!([{"position":0,"visibility":"local","sourceThreadId":"side","sourceItemId":"assistant-item","item":answer}]);
        if let Some(out) = stream.borrow().as_ref() {
            let _ = out.unbounded_send(
                json!({"kind":"snapshot","snapshotSequence":sequence,"projection":frame}),
            );
            let _ = out.unbounded_send(json!({"kind":"synchronized"}));
        }
    });
    let socket = local.clone();
    let held =
        matches!(props.case, LostSideMessage | PendingForks).then(|| local.defer_reply(WRITE));
    on_key("f9", move |_| {
        let _ = &held;
        socket.disconnect_sockets();
    });
    for _ in 0..4 {
        local.reply(
            TITLES,
            Ok(json!({"unloaded":"Unloaded fork","archived":"Archived fork"})),
        );
    }
    let delayed = if matches!(props.case, DelayedParent | RemovedRemoteParent) {
        Some(remote.defer_reply(TITLES))
    } else {
        None
    };
    let delayed = Rc::new(std::cell::RefCell::new(delayed));
    on_key("f8", move |_| {
        if let Some(send) = delayed.borrow_mut().take() {
            let _ = send.send(Ok(json!({"parent":"Parent"})));
        }
    });
    let failure = json!({"_tag":"OrchestrationV2GetShellSnapshotError","message":"Failed to load orchestration V2 thread"});
    match props.case {
        DeletedParent | DelayedParent => remote.reply(TITLES, Ok(json!({}))),
        UnreadableParent => remote.reply(TITLES, Err(failure)),
        _ => remote.reply(TITLES, Ok(json!({"parent":"Parent"}))),
    }
    if props.case == UncertainMessage {
        local.reply(WRITE, Ok(json!({"sequence":"invalid acknowledgement"})));
    }
    if props.case == DelayedRejection {
        let reply = std::cell::RefCell::new(Some(local.defer_reply(WRITE)));
        on_key("f5", move |_| {
            let _=reply.borrow_mut().take().expect("pending message").send(Err(json!({"_tag":"OrchestrationV2DispatchCommandError","message":"refused","commandId":"cmd","commandType":"message.dispatch"})));
        });
    }
    if matches!(props.case, DelayedMerge | RefusedSlash) {
        let held = std::cell::RefCell::new(Some(local.defer_reply(WRITE)));
        on_key("shift+f9", move |_| {
            let _ = held
                .borrow_mut()
                .take()
                .expect("merge in flight")
                .send(if props.case == RefusedSlash {Err(json!({"_tag":"OrchestrationV2DispatchCommandError","message":"refused","commandId":"cmd","commandType":"thread.fork"}))} else {Ok(json!({"sequence":9}))});
        });
    }
    if matches!(
        props.case,
        SlashOk | SlashFlip | DroppedSlash | RealComposer | RefusedMessage
    ) {
        local.reply(WRITE, Ok(json!({"sequence":2})));
        if props.case == RefusedMessage {
            local.reply(WRITE, Err(json!({"_tag":"OrchestrationV2DispatchCommandError","message":"Prompt refused by server","commandId":"cmd","commandType":"message.dispatch"})));
        } else if props.case == SlashOk {
            local.reply(WRITE, Ok(json!({"sequence":3})));
        } else {
            let held = std::cell::RefCell::new(Some(local.defer_reply(WRITE)));
            on_key("shift+f9", move |_| {
                if let Some(send) = held.borrow_mut().take() {
                    let ack = if props.case == DroppedSlash {
                        json!({"sequence":"lost"})
                    } else {
                        json!({"sequence":3})
                    };
                    let _ = send.send(Ok(ack));
                }
            });
        }
    }
    if props.case == UncertainSlash {
        local.reply(WRITE, Ok(json!({"sequence":2})));
        local.reply(WRITE, Ok(json!({"sequence":"lost acknowledgement"})));
    }
    if props.case == LostButtonFork {
        local.reply(WRITE, Ok(json!({"sequence":"lost acknowledgement"})));
    }
    if props.case == RejectFirstCommand {
        local.reply(WRITE,Err(json!({"_tag":"OrchestrationV2DispatchCommandError","message":"rejected","commandId":"test","commandType":"test"})));
    }
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        local.platform().with_environment(&remote),
        store.clone(),
        OrchestrationV2CreationSource::Web,
        spawn,
    );
    provide_context(crate::runtime::services::settings::settings(&client));
    provide_context(Rt::new(store, Rc::new(client.clone()), Choice::Client));
    let host = PanelHost::new(Default::default(), |_| {});
    provide_context(host);
    let panel = host.panel(origin.clone());
    let keys = matches!(
        props.case,
        PermissionShortcut | AttachmentReconnect | ManagedPermissions
    )
    .then(|| {
        let runtime = rt();
        let keys = crate::keys::bindings::Keybindings::attach(
            runtime.store.store(),
            runtime.environments_signal(),
            signal(Some(EnvironmentId("local".into()))),
        );
        provide_context(keys);
        keys
    });
    if props.case == PendingForks {
        on_key("f5", move |_| {
            nav.open(Route::Thread(key("remote", "fork")))
        });
    }
    on_key("f2", move |_| {
        open(host, &key("local", "fork"), ThreadId("other".into()))
    });
    let registry = super::super::PanelRegistry::new(vec![registration(&client, host)]);
    let registration = registry
        .registration(SurfaceKind::SideChat)
        .expect("side chat registration");
    let renderer = use_context::<DetailsRelationships>().expect("details registration");
    if props.case == RetainedClose {
        let client = stored(client.clone());
        let retained = stored(None::<Actions>);
        on_key("shift+f4", move |_| {
            let origin =
                BoundThread::capture(&client.get(), key("local", "fork")).expect("bound parent");
            retained.replace(Some(Actions::new(origin, true.into())));
        });
        on_key("shift+f6", move |_| {
            pane::close_pane(
                &client.get(),
                retained.get().expect("captured close"),
                host,
                "side-chat:side",
                || {},
            );
        });
    }
    if props.case == RunningChild {
        let store = client.store().clone();
        on_key("shift+f10", move |_| {
            let key = key("local", "side");
            let session = store.snapshot().environments[&key.environment].session;
            store.update_thread(&key, session, |state| {
                let run =
                    &mut Rc::make_mut(state.projection.as_mut().expect("child projection")).runs[0];
                run.id = t3_contracts::orchestration_v2_id_table::IdOrIndex::Id(
                    t3_contracts::base_schemas::RunId("replacement-run".into()),
                );
                state.sequence += 1;
                true
            });
        });
    }
    if matches!(
        props.case,
        ReconnectDraft | RejectFirstCommand | AttachmentReconnect | Workflow
    ) {
        let client = client.clone();
        on_key("shift+f8", move |_| {
            let client = client.clone();
            owner.spawn(async move {
                client
                    .reconnect(&key("local", "fork").environment)
                    .await
                    .expect("new session");
            });
        });
    }
    let setup = client.clone();
    let pairing = local.pairing();
    let peer = remote.pairing();
    owner.spawn(async move {
        if props.case != OfflineMachine {
            setup.pair(peer).await.expect("remote session");
        }
        setup.pair(pairing).await.expect("local session");
        if props.case == ModifierEnter {
            setup
                .settings()
                .update_client(
                    serde_json::from_value(json!({"sendShortcut":"mod-enter"}))
                        .expect("settings patch"),
                )
                .await
                .expect("send shortcut");
        }
        if props.case == ProviderSubagentBar {
            let drafts = setup.composer_drafts();
            drafts.load().await.expect("load native child draft");
            drafts
                .set_prompt(
                    &key("local", "fork"),
                    "Keep the native child draft".into(),
                    27,
                )
                .expect("seed native child draft");
        }
        setup.open_thread(&key("local", "fork"));
    });
    {
        let store = client.store().clone();
        let s1 = store.clone();
        on_key("ctrl+shift+f9", move |_| {
            edit_workflow_agents(&s1, |agents| {
                for agent in agents.iter_mut() {
                    if matches!(&agent.id, t3_contracts::orchestration_v2_id_table::IdOrIndex::Id(id) if id.0 == "active-agent")
                    {
                        agent.progress = Some(Some("Second progress".into()));
                        if let Some(Some(workflow)) = &mut agent.workflow {
                            workflow.agents[0].prompt =
                                Some(Some("Inspect the revised API".into()));
                        }
                    }
                }
            })
        });
        let s2 = store.clone();
        on_key("ctrl+shift+f10", move |_| {
            edit_workflow_agents(&s2, |agents| {
                agents.retain(|agent| !matches!(&agent.id, t3_contracts::orchestration_v2_id_table::IdOrIndex::Id(id) if id.0 == "active-agent"))
            });
            let environment = EnvironmentId("local".into());
            let session = s2.snapshot().environments[&environment].session;
            s2.update_shell(&environment, session, |shell| {
                Rc::make_mut(shell.snapshot.as_mut().expect("shell"))
                    .threads
                    .retain(|thread| thread.id.0 != "active-child");
                true
            });
        });
    }
    if props.case == WorkflowPhases {
        workflow_update_keys(client.store());
    }
    let active = computed(move || nav.top() == Route::Thread(key("local", "fork")));
    let show_lineage = signal(true);
    on_key("ctrl+f4", move |_| {
        show_lineage.update(|show| *show = !*show)
    });
    on_key("f7", move |_| nav.open(Route::Home));
    on_key("f1", move |_| nav.open(Route::Thread(key("local", "fork"))));
    let wire = local.clone();
    let read = client.store().clone();
    on_key("f4", move |_| {
        let writes = wire.calls(WRITE);
        let target = writes
            .iter()
            .rev()
            .find(|write| write["type"] == "thread.fork")
            .expect("fork request")["targetThreadId"]
            .as_str()
            .expect("fork target");
        let env = key("local", "fork").environment;
        let session = read.snapshot().environments[&env].session;
        read.update_shell(&env, session, |state| {
            let shell = Rc::make_mut(state.snapshot.as_mut().expect("shell"));
            let mut new = shell.threads[2].clone();
            new.id = ThreadId(target.to_owned());
            shell.threads.push(new);
            true
        });
    });
    if props.case == StaleSubscriptions || props.case == RemovedRemoteParent {
        let store = client.store().clone();
        let count = Cell::new(false);
        on_key("f5", move |_| {
            let parent = key("local", "fork");
            let session = store.snapshot().environments[&parent.environment].session;
            if props.case == RemovedRemoteParent {
                store.update_shell(&parent.environment, session, |s| {
                    Rc::make_mut(s.snapshot.as_mut().expect("shell")).threads[0].delegated_from =
                        None;
                    true
                });
                store.update_thread(&parent, session, |s| {
                    let projection = Rc::make_mut(s.projection.as_mut().expect("projection"));
                    projection.thread.delegated_from = None;
                    let remote = projection.subagents[1]
                        .remote_child
                        .as_mut()
                        .and_then(Option::as_mut)
                        .expect("remote agent");
                    remote.thread_id = ThreadId("parent".into());
                    true
                });
            } else if count.replace(true) {
                store.update_shell(&parent.environment, session, |s| {
                    s.status = t3_client::types::SyncStatus::Cached;
                    true
                });
            } else {
                store.update_thread(&key("local", "side"), session, |s| {
                    s.status = t3_client::types::SyncStatus::Cached;
                    true
                });
            }
        });
    }
    let raw_wire = local.clone();
    let title_wire = local.clone();
    let drafts = client.composer_drafts();
    let probe_drafts = drafts.clone();
    if matches!(props.case, AttachmentSend | AttachmentReconnect) {
        let attachments = drafts.clone();
        on_key("shift+f4", move |_| {
            let key = attachments.thread_draft_key(&key("local", "side"));
            attachments
                .update(|document| {
                    t3_client::thread_views::composer::web_content::add_images(
                        document,
                        &key,
                        &[json!({
                            "id":"draft-picture","type":"image","name":"side-picture.png",
                            "mimeType":"image/png","sizeBytes":68,"previewUrl":"",
                            "uploadedAttachmentId":"stored-picture","uploadEnvironmentId":"local"
                        })],
                        true,
                    );
                    Ok(())
                })
                .expect("stage child image");
        });
    }
    let read_drafts = drafts.clone();
    let raw_history = signal(String::new());
    on_key("ctrl+f6", move |_| {
        raw_history.set(format!(
            "live elapsed timers {}",
            crate::screens::thread::subagents::live_elapsed_timers()
        ));
    });
    if props.case == AttachmentDraft {
        let saved = Rc::new(std::cell::RefCell::new(None::<Rc<GuardedModelPick>>));
        let capture = saved.clone();
        provide_context(ModelPickProbe(Rc::new(move |pick| {
            *capture.borrow_mut() = Some(pick);
        })));
        on_key("ctrl+f5", move |_| {
            let pick = saved.borrow_mut().take().expect("mounted picker");
            owner.spawn(async move {
                let result = pick(t3_contracts::model_selection::ModelSelection {
                    instance_id: t3_contracts::provider_instance::ProviderInstanceId(
                        "codex".into(),
                    ),
                    model: "picked-model".into(),
                    options: None,
                })
                .await;
                let message = result
                    .err()
                    .map_or_else(|| "accepted".into(), |error| error.to_string());
                raw_history.set(format!("retained model pick {message}"));
            });
        });
    }

    on_key("ctrl+f3", move |_| {
        let view = probe_drafts.view(&key("local", "side"));
        raw_history.set(format!("child draft [{}]", view.prompt));
    });
    on_key("shift+f2", move |_| {
        raw_history.set(format!("lookups {}", json!(title_wire.calls(TITLES))));
    });
    on_key("shift+f3", move |_| {
        raw_history.set(format!(
            "parent draft [{}]",
            read_drafts.view(&key("local", "fork")).prompt
        ));
    });
    on_key("shift+f7", move |_| {
        drafts
            .set_prompt(&key("local", "fork"), "new draft".into(), 9)
            .expect("new edit");
    });
    on_key("f12", move |_| {
        let calls = if props.case == Workflow {
            raw_wire.calls("orchestration.stopWorkflow")
        } else {
            raw_wire.calls(WRITE)
        };
        raw_history.set(format!("raw {}", json!(calls)));
    });
    if props.case == CollidingIds {
        let drafts = client.composer_drafts();
        let reader = drafts.clone();
        on_key("shift+f1", move |_| {
            raw_history.set(format!(
                "child drafts [{}] [{}]",
                reader.view(&key("local", "side")).prompt,
                reader.view(&key("remote", "side")).prompt
            ));
        });
        on_key("shift+f8", move |_| {
            drafts
                .set_prompt(&key("remote", "side"), "remote revision".into(), 15)
                .expect("external draft edit");
        });
    }
    let new_chat = registration.open.clone();
    let unavailable = registration.unavailable;
    let history = signal(String::new());
    let remote_read = remote.clone();
    on_key("f6", move |_| {
        let writes = local
            .calls(WRITE)
            .iter()
            .map(|v| {
                let summary = match v["type"].as_str() {
                    Some("subagent.stop") => &v["runId"],
                    Some("thread.runtime-mode.set") => &v["runtimeMode"],
                    Some("thread.model-selection.set") => &v["modelSelection"]["model"],
                    _ => &v["text"],
                };
                json!([v["type"], v["threadId"], summary])
            })
            .collect::<Vec<_>>();
        if props.case == PendingForks {
            history.set(format!(
                "fork counts {} / {}",
                writes.len(),
                remote_read.calls(WRITE).len()
            ));
        } else if props.case == CollidingIds {
            let peer = remote_read
                .calls(WRITE)
                .iter()
                .map(|c| json!([c["threadId"], c["text"]]))
                .collect::<Vec<_>>();
            history.set(format!(
                "local writes {} · remote writes {}",
                json!(writes),
                json!(peer)
            ));
        } else {
            history.set(format!(
                "writes {} · reads {}",
                json!(writes),
                json!(remote_read.calls(TITLES))
            ));
        }
    });
    let showing = computed(move || panel.get().active().cloned());
    let visible = computed(move || showing.with(Option::is_some));
    let context = SurfaceContext {
        host,
        thread: origin.clone(),
        surface: showing,
        visible,
    };
    let tabs = (props.case == TabMetadata).then(|| {
        on_key("f5", move |_| nav.open(Route::NewThread));
        super::super::right_panel_tabs(host, origin.clone(), registry, view())
    });
    let submitted = signal(String::new());
    let composer = matches!(
        props.case,
        RealComposer
            | RefusedMessage
            | PermissionShortcut
            | AttachmentReconnect
            | ProviderSubagentBar
            | ArchivedProviderSubagent
            | AppSubagentComposer
            | ProviderCreatedThread
    )
    .then(|| crate::screens::thread::composer::thread_composer(client.clone(), origin.clone()));
    let slash = matches!(
        props.case,
        UncertainSlash | SlashOk | SlashFlip | DroppedSlash | RefusedSlash | EditedSlash
    )
    .then(|| {
        control(
            t("Send message"),
            Icon::Send,
            || false,
            move || {
                let draft = if props.case == EditedSlash {
                    "new draft"
                } else {
                    "/btw one question"
                };
                client
                    .composer_drafts()
                    .set_prompt(&key("local", "fork"), draft.into(), draft.len())
                    .expect("parent editor draft");
                let result = crate::screens::composer::send::send_message(
                    &client,
                    &key("local", "fork"),
                    "/btw one question".into(),
                    t3_client::operations::ComposerDispatchMode::Auto,
                    Default::default(),
                );
                if matches!(props.case, DroppedSlash | RefusedSlash) {
                    drop(result);
                    return;
                }
                owner.spawn(async move {
                    submitted.set(format!(
                        "Composer consumed command {}",
                        result.await.is_ok()
                    ));
                });
            },
        )
    });
    let peer_view = if props.case == CollidingIds {
        let peer_key = key("remote", "fork");
        let peer_panel = host.panel(peer_key.clone());
        let peer_surface = computed(move || peer_panel.get().active().cloned());
        let peer_visible = computed(move || {
            nav.top() == Route::Thread(key("remote", "fork")) && peer_surface.with(Option::is_some)
        });
        let peer_context = SurfaceContext {
            host,
            thread: peer_key.clone(),
            surface: peer_surface,
            visible: peer_visible,
        };
        let render = registration.render.clone();
        on_key("f5", move |_| {
            nav.open(Route::Thread(peer_key.clone()));
            open(host, &peer_key, ThreadId("side".into()));
        });
        Some(when(
            move || peer_visible.get(),
            move || {
                view()
                    .w_full()
                    .h(px(420.0))
                    .child(render(peer_context.clone()))
            },
        ))
    } else {
        None
    };
    let content = toast_provider(
        view()
            .w_full()
            .h_full()
            .child(text(move || {
                SharedString::from(nav.top().thread().map_or_else(
                    || "home".to_owned(),
                    |k| format!("{}/{}", k.environment.0, k.thread.0),
                ))
            }))
            .child(tabs)
            .child(text(move || {
                unavailable
                    .get()
                    .map(|reason| reason.resolve().to_string())
                    .unwrap_or_default()
            }))
            .child(text(move || history.get()))
            .child(text(move || raw_history.get()))
            .child(text(move || submitted.get()))
            .child(composer)
            .child((props.case == PermissionShortcut).then(|| {
                text_field(
                    signal(String::new()),
                    t("Outside side chat"),
                    t("Outside side chat"),
                    InputSize::Default,
                    || {},
                )
            }))
            .child(
                matches!(props.case, ProviderSubagentBar | ArchivedProviderSubagent).then(|| {
                    view()
                        .h(px(360.0))
                        .child(crate::screens::thread::timeline::timeline(origin.clone()))
                }),
            )
            .child(slash)
            .child(peer_view)
            .child(control(
                t("Side chat"),
                Icon::MessagesSquare,
                move || unavailable.get().is_some(),
                move || {
                    if let Some(key) = nav.top().thread() {
                        new_chat(key.clone());
                    }
                },
            ))
            .child((renderer.0)(
                origin,
                Prop::bind(move || active.get()),
                Prop::bind(move || show_lineage.get()),
                true.into(),
                signal(false),
            ))
            .child(when(
                move || visible.get(),
                move || {
                    view()
                        .h(px(480.0))
                        .w_full()
                        .child((registration.render)(context.clone()))
                },
            )),
        Position::TopRight,
    );
    if let Some(keys) = keys {
        crate::keys::bindings::keyboard_events(keys, content).into_element()
    } else {
        content.into_element()
    }
}

fn start(case: Scenario) -> Headless {
    let mut app = Headless::start(EngineConfig {
        viewport: size(px(900.0), px(1100.0)),
        environment: nsh_core::platform::Environment {
            os: nsh_core::platform::Os::Linux,
            idiom: nsh_core::platform::Idiom::Desktop,
            ..Default::default()
        },
        ui_sets: crate::registries(),
        picker: (case == AttachmentDraft).then(|| std::sync::Arc::new(SideChatFilePicker) as _),
        clock: if matches!(case, Workflow | WorkflowPhases | ProviderSubagentBar) {
            let started = t3_client::time::epoch_ms(NOW).expect("fixture start") as u64;
            nsh_core::time::Clock::manual(
                std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_millis(started),
            )
        } else {
            nsh_core::time::Clock::system()
        },
        ..EngineConfig::new(Root::new::<LineageFixture>(move || FixtureProps { case }))
    })
    .expect("headless");
    app.wait_for("text:Previous agents")
        .expect("live thread projection");
    app
}

#[test]
fn remote_parent_uses_its_own_environment_and_handles_deleted_unreadable_and_late_replies() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    for (case, expected) in [
        (Delegated, "remote/parent"),
        (DeletedParent, "The parent thread was deleted"),
        (UnreadableParent, "Could not open the parent thread"),
        (DelayedParent, "home"),
    ] {
        let mut app = start(case);
        app.press(&format!("role:button[{REMOTE}]"))
            .expect("parent row");
        if case == DelayedParent {
            app.press_key("f7").expect("leave child");
            app.press_key("f8").expect("release reply");
        }
        app.wait_for(expected).expect("lookup outcome");
        app.press_key("f6").expect("inspect destination");
        app.wait_for(r#"writes [] · reads [{"threadIds":["parent"]}]"#)
            .expect("only remote read");
        if case == DeletedParent || case == UnreadableParent {
            assert!(app.screen().shows("local/fork"));
        }
        if case == DelayedParent {
            assert!(!app.screen().shows("remote/parent"));
            assert!(!app.screen().shows("The parent thread was deleted"));
            app.press_key("f1").expect("return to child");
            app.wait_for("text:Previous agents")
                .expect("lineage remounted");
            app.press(&format!("role:button[{REMOTE}]"))
                .expect("new parent read");
            app.wait_for("The parent thread was deleted")
                .expect("fresh reply");
            app.press_key("f6").expect("read count");
            app.wait_for(
                r#"writes [] · reads [{"threadIds":["parent"]},{"threadIds":["parent"]}]"#,
            )
            .expect("two distinct user actions");
        }
    }
}

#[test]
fn missing_archived_and_deleted_forks_and_previous_agents_follow_the_web_rows() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(OfflineMachine);
    app.wait_for("Archived fork")
        .expect("current archived title");
    assert!(app.screen().shows("Unloaded fork"));
    assert!(!app.screen().shows("deleted"));
    assert!(!app.screen().shows("Old archived title"));
    assert!(!app.screen().shows("Idle child"));
    assert!(!app.screen().shows(REMOTE_AGENT));
    app.press("role:button[Previous agents]").expect("expand");
    app.wait_for(REMOTE_AGENT).expect("remote agent");
    app.hover(&format!("role:button[{REMOTE_AGENT}]"))
        .expect("hover");
    app.wait_for(&format!(
        "{REMOTE_AGENT}\nRuns on {MACHINE}. Connect to it to open the thread there."
    ))
    .expect("unavailable child hint");
    app.hover(&format!("role:button[{REMOTE}]"))
        .expect("hover parent");
    app.wait_for(&format!(
        "{REMOTE}\nDelegated from a linked environment. Connect to it to open the parent thread."
    ))
    .expect("unavailable parent hint");
    app.press("role:button[Idle child]")
        .expect("open omitted child");
    app.wait_for("local/omitted-child").expect("navigated");
}

#[test]
fn lineage_and_side_chat_tooltips_keep_full_titles_and_open_the_child_in_its_parent() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(Ready);
    for (title, hint) in [
        (SOURCE, "Open parent thread in this chat"),
        (SIDE, "Open side chat in this chat"),
    ] {
        app.hover(&format!("role:button[{title}]")).expect("hover");
        app.wait_for(&format!("{title}\n{hint}"))
            .expect("full title");
    }
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open side chat");
    app.wait_for(CHILD_INPUT).expect("child projection mounted");
    app.type_text(CHILD_INPUT, "just the child")
        .expect("compose");
    app.press_key("enter").expect("send");
    app.press_key("f6").expect("inspect write");
    app.wait_for(r#"writes [["message.dispatch","side","just the child"]] · reads []"#)
        .expect("one send on child");
    app.press("role:button[Close side chat]").expect("close");
    app.wait_for_gone(CHILD_INPUT, WAIT).expect("child closed");
    assert!(app.screen().shows("local/fork"));
}

#[test]
fn rejected_merge_and_disconnect_can_be_retried_and_success_clears_the_error() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    for (action, error, expected) in [
        (
            format!("Merge back to {SOURCE}").as_str(),
            "Could not merge back",
            "local/source",
        ),
        (
            "Disconnect agent session",
            "Could not disconnect agent session",
            "local/fork",
        ),
    ] {
        let mut app = start(RejectFirstCommand);
        let press = |app: &mut Headless| {
            if action == "Disconnect agent session" {
                app.press("role:button[More thread actions]").expect("menu");
            }
            app.press(&format!("text:{action}")).expect("command");
        };
        press(&mut app);
        app.wait_for(error).expect("rejection");
        assert!(app.screen().shows("local/fork"));
        press(&mut app);
        app.wait_for_gone(error, WAIT).expect("old failure gone");
        app.wait_for(expected).expect("accepted route");
    }
}

#[test]
fn streamed_child_responses_leave_the_screen_with_the_parent() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(Ready);
    app.press_key("f10").expect("script child stream");
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open child");
    app.press_key("f3").expect("first snapshot");
    app.wait_for("Child streamed response 1")
        .expect("child timeline");
    app.press_key("f3").expect("next snapshot");
    app.wait_for("Child streamed response 2")
        .expect("live child timeline");
    app.press_key("f7").expect("leave parent");
    app.press_key("f3").expect("late snapshot");
    app.wait_for("home").expect("new route");
    for sequence in 1..=3 {
        assert!(
            !app.screen()
                .shows(&format!("Child streamed response {sequence}"))
        );
    }
}

#[test]
fn losing_the_side_chat_socket_after_a_send_reports_uncertain_delivery_once() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(LostSideMessage);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open child");
    app.wait_for(CHILD_INPUT).expect("child loaded");
    app.type_text(CHILD_INPUT, "unacknowledged")
        .expect("compose");
    app.press_key("enter").expect("send");
    app.type_text(CHILD_INPUT, "second text entered while waiting")
        .expect("new draft");
    app.press_key("enter").expect("second enter");
    app.press_key("f6").expect("inspect pending write");
    let writes = r#"writes [["message.dispatch","side","unacknowledged"]] · reads []"#;
    app.wait_for(writes).expect("one outstanding write");
    app.press_key("f9").expect("lose connection");
    app.wait_for("Connection lost. The change may not have applied.")
        .expect("uncertain result");
    app.press_key("f6").expect("inspect final writes");
    assert!(app.screen().shows(writes));
}

#[test]
fn open_a_new_side_chat_waits_for_the_fork_then_close_releases_it() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(Ready);
    app.press("role:button[Side chat]").expect("open");
    app.press_key("f6").expect("read request");
    app.wait_for(r#"writes [["thread.fork",null,null]] · reads []"#)
        .expect("one fork");
    app.press_key("f4").expect("publish new child");
    app.wait_for(CHILD_INPUT).expect("child arrived");
    app.press("role:button[Close side chat]")
        .expect("close unused child");
    app.wait_for_gone(CHILD_INPUT, WAIT).expect("pane closed");
    app.press_key("f6").expect("read cleanup");
    let log = app
        .screen()
        .texts()
        .into_iter()
        .find(|t| t.starts_with("writes "))
        .expect("command log");
    assert!(log.contains("thread.delete"), "{log}");
    assert!(app.screen().shows("local/fork"));
}

#[test]
fn a_persisted_tab_pointing_to_an_unrelated_thread_can_only_be_closed() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(Ready);
    app.press_key("f2").expect("restore obsolete tab");
    app.wait_for("This side chat was deleted.")
        .expect("no child data");
    app.wait_for_gone(CHILD_INPUT, WAIT)
        .expect("no composer for this thread");
    app.press("role:button[Close side chat]")
        .expect("close stale tab");
    app.wait_for_gone("This side chat was deleted.", WAIT)
        .expect("unmounted");
    app.press_key("f6").expect("inspect commands");
    assert!(app.screen().shows("writes [] · reads []"));
}

#[test]
fn a_loaded_remote_parent_uses_its_live_title_and_still_checks_that_machine() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(LoadedRemoteParent);
    app.wait_for("Live remote title")
        .expect("remote shell title");
    assert!(!app.screen().shows("Wrong machine"));
    app.press("role:button[Live remote title]").expect("parent");
    app.wait_for("remote/parent").expect("remote route");
    app.press_key("f6").expect("inspect destination");
    app.wait_for(r#"writes [] · reads [{"threadIds":["parent"]}]"#)
        .expect("authoritative remote lookup");
}

#[test]
fn read_only_connections_can_read_a_side_chat_and_cannot_start_or_change_it() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(ReadOnly);
    let _ = app.press("role:button[Side chat]");
    app.press(&format!("role:button[{SIDE}]"))
        .expect("read child");
    app.wait_for(CHILD_INPUT).expect("child timeline loaded");
    let _ = app.press("role:button[Delete side chat]");
    app.wait_for_gone(
        "text:This permanently clears its conversation history.",
        WAIT,
    )
    .expect("delete unavailable");
    app.press("role:button[Close side chat]").expect("close");
    app.wait_for_gone(
        "text:Connection or selection changed. Review and try again.",
        WAIT,
    )
    .expect("read-only close did not attempt a write");
    app.wait_for_gone("text:Could not delete the side chat", WAIT)
        .expect("no forbidden release attempted");
    app.press_key("f6").expect("inspect commands");
    assert!(app.screen().shows("writes [] · reads []"));
}

#[test]
fn identical_child_ids_on_two_environments_never_share_a_timeline_or_send() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(CollidingIds);
    app.press_key("f10").expect("arm local stream");
    app.press(&format!("role:button[{SIDE}]"))
        .expect("local child");
    app.press_key("f3").expect("local reply");
    app.wait_for("Child streamed response 1")
        .expect("local message");
    app.press_key("f5")
        .expect("select remote parent and its child");
    app.wait_for("Remote child with the same ID")
        .expect("remote subscription");
    app.press_key("f3").expect("late local frame");
    assert!(!app.screen().shows("Child streamed response 1"));
    assert!(!app.screen().shows("Child streamed response 2"));
    app.type_text(CHILD_INPUT, "remote only")
        .expect("remote editor");
    app.press_key("enter").expect("send");
    app.press_key("f6").expect("inspect both destinations");
    app.wait_for(r#"local writes [] · remote writes [["side","remote only"]]"#)
        .expect("remote socket alone wrote");
}

#[test]
fn an_uncertain_slash_command_is_consumed_once_and_its_warning_remains_visible() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(UncertainSlash);
    app.press("role:button[Send message]")
        .expect("submit slash command");
    app.press_key("f4").expect("publish fork");
    app.wait_for("Connection lost. The change may not have applied.")
        .expect("uncertain acknowledgement");
    app.wait_for_gone("text:Could not start a side chat.", WAIT)
        .expect("warning replaces failure toast");
    app.wait_for("Composer consumed command true")
        .expect("command cleared");
    app.wait_for_gone(CHILD_INPUT, WAIT)
        .expect("no tab for an unacknowledged initial turn");
    app.press_key("f6").expect("inspect calls");
    let log = app
        .screen()
        .texts()
        .into_iter()
        .find(|s| s.starts_with("writes "))
        .expect("server calls");
    assert_eq!(log.matches("message.dispatch").count(), 1);
    assert!(log.contains("one question"));
    assert_eq!(log.matches("thread.delete").count(), 1);
}

#[test]
fn side_chat_honors_the_modifier_send_setting_and_keeps_newlines() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(ModifierEnter);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("side chat");
    app.wait_for(CHILD_INPUT).expect("composer");
    app.type_text(CHILD_INPUT, "first line").expect("compose");
    app.press_key("enter").expect("newline");
    app.type_text(CHILD_INPUT, "next line").expect("continue");
    app.press_key("f6").expect("inspect before submit");
    assert!(app.screen().shows("writes [] · reads []"));
    app.press_key("ctrl+enter").expect("configured submit");
    app.press_key("f6").expect("inspect after submit");
    app.wait_for(r#"writes [["message.dispatch","side","first line\nnext line"]] · reads []"#)
        .expect("multiline message");
}

#[test]
fn cached_streams_hide_the_child_timeline_and_parent_relationships() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(StaleSubscriptions);
    app.press_key("f10").expect("arm stream");
    app.press(&format!("role:button[{SIDE}]")).expect("child");
    app.press_key("f3").expect("publish");
    app.wait_for("Child streamed response 1")
        .expect("live message");
    app.press_key("f5").expect("child stream stale");
    app.wait_for_gone("Child streamed response 1", WAIT)
        .expect("cached message hidden");
    app.wait_for_gone(CHILD_INPUT, WAIT)
        .expect("cached child cannot submit");
    app.press_key("f5").expect("parent shell stale");
    app.wait_for_gone("text:Previous agents", WAIT)
        .expect("cached relationship rows hidden");
}

#[test]
fn a_parent_removed_while_its_lookup_is_in_flight_cannot_navigate() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(RemovedRemoteParent);
    app.press(&format!("role:button[{REMOTE}]"))
        .expect("start read");
    app.press_key("f5").expect("remove relationship");
    app.wait_for_gone(&format!("role:button[{REMOTE}]"), WAIT)
        .expect("row gone");
    app.press_key("f8").expect("release lookup");
    app.wait_for("Connection or selection changed. Review and try again.")
        .expect("stale relation refused");
    assert!(app.screen().shows("local/fork"));
}

#[test]
fn a_pending_fork_blocks_another_start_only_on_the_same_thread_and_session() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(PendingForks);
    app.press("role:button[Side chat]").expect("first fork");
    app.press("role:button[Side chat]").expect("second press");
    app.wait_for("A side chat is already starting.")
        .expect("duplicate refused");
    app.press_key("f6").expect("check local writes");
    app.wait_for("fork counts 1 / 0")
        .expect("single local request");
    app.press_key("f5").expect("select remote thread");
    app.press("role:button[Side chat]").expect("start there");
    app.press_key("f6").expect("check peer writes");
    app.wait_for("fork counts 1 / 1")
        .expect("independent peer request");
}

#[test]
fn a_message_with_an_invalid_acknowledgement_is_not_restored_for_another_enter() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(UncertainMessage);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("side chat");
    app.wait_for(CHILD_INPUT).expect("composer");
    app.type_text(CHILD_INPUT, "unconfirmed").expect("type");
    app.press_key("enter").expect("send");
    app.wait_for("Connection lost. The change may not have applied.")
        .expect("unknown delivery");
    app.press_key("enter").expect("no replay");
    app.press_key("f6").expect("inspect");
    app.wait_for(r#"writes [["message.dispatch","side","unconfirmed"]] · reads []"#)
        .expect("single write");
}

#[test]
fn a_definite_message_rejection_restores_the_submitted_text_only_if_the_editor_is_empty() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    for edited in [false, true] {
        let mut app = start(DelayedRejection);
        app.press(&format!("role:button[{SIDE}]"))
            .expect("side chat");
        app.wait_for(CHILD_INPUT).expect("composer");
        app.type_text(CHILD_INPUT, "original").expect("compose");
        app.press_key("enter").expect("send");
        if edited {
            app.type_text(CHILD_INPUT, "replacement")
                .expect("edit while waiting");
        }
        app.press_key("f5").expect("definite refusal");
        app.wait_for("Could not send the side chat message.")
            .expect("feedback");
        app.press_key("enter").expect("retry");
        app.press_key("f6").expect("inspect");
        let next = if edited { "replacement" } else { "original" };
        app.wait_for(&format!(r#"writes [["message.dispatch","side","original"],["message.dispatch","side","{next}"]] · reads []"#)).expect("correct retry");
    }
}

#[test]
fn side_chat_tabs_use_the_bound_child_title_and_drafts_explain_when_forking_opens() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(TabMetadata);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open child");
    app.wait_for(&format!("label:Close {SIDE}"))
        .expect("named panel tab");
    app.press_key("f5").expect("new draft");
    app.wait_for("Side chats start after the first message.")
        .expect("draft reason");
}

#[test]
fn draft_survives_leaving_and_returning() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(Ready);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open child");
    app.wait_for(CHILD_INPUT).expect("composer");
    app.type_text(CHILD_INPUT, "unsent draft").expect("type");
    app.press_key("f7").expect("home");
    app.press_key("f1").expect("back");
    app.wait_for(CHILD_INPUT).expect("composer again");
    app.type_text(CHILD_INPUT, "!").expect("focus and mark");
    app.press_key("enter").expect("send");
    app.press_key("f6").expect("inspect");
    let log = app
        .screen()
        .texts()
        .into_iter()
        .find(|t| t.starts_with("writes "))
        .expect("log")
        .to_string();
    assert!(
        log.contains("unsent draft"),
        "draft lost across navigation: {log}"
    );
}

#[test]
fn delete_flow() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(Ready);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open child");
    app.wait_for(CHILD_INPUT).expect("composer");
    app.press("role:button[Delete side chat]").expect("delete");
    let confirm = app
        .wait_for("This permanently clears its conversation history.")
        .is_ok();
    if confirm {
        app.press("role:button[Delete]").expect("confirm");
    }
    app.press_key("f12").expect("raw");
    let log = app
        .screen()
        .texts()
        .into_iter()
        .find(|t| t.starts_with("raw "))
        .expect("log")
        .to_string();
    let gone = app.wait_for_gone(CHILD_INPUT, WAIT).is_ok();
    assert!(confirm, "confirmation skipped");
    assert!(gone, "pane left open after delete");
    assert!(log.contains("thread.delete") && log.contains(r#""onlyIfUnused":false"#));
}

#[test]
fn tab_strip_close_releases_unused() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(TabMetadata);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open child");
    app.wait_for(&format!("label:Close {SIDE}"))
        .expect("named tab");
    app.press(&format!("label:Close {SIDE}"))
        .expect("tab close");
    app.press_key("f12").expect("raw");
    let log = app
        .screen()
        .texts()
        .into_iter()
        .find(|t| t.starts_with("raw "))
        .expect("log")
        .to_string();
    assert!(
        log.contains("thread.delete") && log.contains(r#""onlyIfUnused":true"#),
        "{log}"
    );
}

#[test]
fn pane_close_release_flag() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(Ready);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open child");
    app.wait_for(CHILD_INPUT).expect("composer");
    app.press("role:button[Close side chat]").expect("close");
    app.press_key("f12").expect("raw");
    let log = app
        .screen()
        .texts()
        .into_iter()
        .find(|t| t.starts_with("raw "))
        .expect("log")
        .to_string();
    assert!(
        log.contains("thread.delete") && log.contains(r#""onlyIfUnused":true"#),
        "{log}"
    );
}

#[test]
fn bring_back_from_pane() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(FinishedChild);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open child");
    app.wait_for(CHILD_INPUT).expect("composer");
    app.press("role:button[Bring back]").expect("bring back");
    let ok = app.wait_for("Brought back").is_ok();
    app.press_key("f12").expect("raw");
    let log = app
        .screen()
        .texts()
        .into_iter()
        .find(|t| t.starts_with("raw "))
        .expect("log")
        .to_string();
    assert!(
        ok && log.contains("thread.merge_back") && log.contains("side-run"),
        "{log}"
    );
}

#[test]
fn slash_command_happy_path_opens_tab_and_sends_prompt() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(SlashOk);
    app.press("role:button[Send message]").expect("submit");
    app.press_key("f4").expect("publish fork");
    let tab = app.wait_for(CHILD_INPUT).is_ok();
    app.press_key("f12").expect("raw");
    let log = app
        .screen()
        .texts()
        .into_iter()
        .find(|t| t.starts_with("raw "))
        .expect("log")
        .to_string();
    assert!(tab);
    assert!(log.contains("message.dispatch") && log.contains("one question"));
}

#[test]
fn selection_switch_after_message_ack_consumes_the_command_without_touching_tabs() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(SlashFlip);
    app.press("role:button[Send message]").expect("submit");
    app.press_key("f4").expect("publish fork");
    app.press_key("f7").expect("leave parent");
    app.press_key("shift+f9").expect("ack prompt");
    app.press_key("f12").expect("raw");
    let log = app
        .screen()
        .texts()
        .into_iter()
        .find(|t| t.starts_with("raw "))
        .expect("log")
        .to_string();
    app.wait_for("Composer consumed command true")
        .expect("command consumed");
    assert!(
        !app.screen()
            .shows("Connection lost. The change may not have applied.")
    );
    assert!(!log.contains("thread.delete"), "{log}");
    app.press_key("f1").expect("return to original parent");
    app.wait_for_gone(CHILD_INPUT, WAIT)
        .expect("completion did not open the old tab");
    assert_eq!(log.matches("message.dispatch").count(), 1);
    assert_eq!(log.matches("thread.fork").count(), 1);
}

#[test]
fn draft_survives_unrelated_shell_and_stream_updates() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(Ready);
    app.press_key("f10").expect("arm stream");
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open child");
    app.press_key("f3").expect("child stream frame");
    app.wait_for("Child streamed response 1").expect("frame");
    app.wait_for(CHILD_INPUT).expect("composer");
    app.type_text(CHILD_INPUT, "keep me").expect("type");
    app.press_key("f3").expect("second frame");
    app.wait_for("Child streamed response 2").expect("frame 2");
    app.type_text(CHILD_INPUT, "!").expect("append");
    app.press_key("enter").expect("send");
    app.press_key("f6").expect("inspect");
    let log = app
        .screen()
        .texts()
        .into_iter()
        .find(|t| t.starts_with("writes "))
        .expect("log")
        .to_string();
    assert!(log.contains("keep me!"), "{log}");
}

#[test]
fn stop_targets_the_running_side_turn_and_paging_reveals_six_then_twelve() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(RunningChild);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open child");
    app.wait_for("role:button[Stop generation]")
        .expect("first run");
    app.press_key("shift+f10").expect("replacement turn");
    app.press("role:button[Stop generation]")
        .expect("stop turn");
    app.press_key("f12").expect("inspect commands");
    let log = app
        .screen()
        .texts()
        .into_iter()
        .find(|t| t.starts_with("raw "))
        .expect("history");
    assert!(log.contains("run.interrupt") && log.contains("replacement-run"));
    assert!(log.contains(r#""holdQueue":true"#), "{log}");
    drop(app);
    let mut app = start(ManyChats);
    app.wait_for("role:button[Show 12 more]")
        .expect("first six");
    app.press("role:button[Show 12 more]").expect("show twelve");
    app.press("role:button[Show 2 more]")
        .expect("remaining two");
    app.wait_for_gone("role:button[Show 2 more]", WAIT)
        .expect("complete list");
}

#[test]
fn retained_close_cannot_close_a_tab_after_changing_route_or_active_tab() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    for switch_tab in [false, true] {
        let mut app = start(RetainedClose);
        app.press(&format!("role:button[{SIDE}]"))
            .expect("open child");
        app.wait_for(CHILD_INPUT).expect("live child");
        app.press_key("shift+f4").expect("capture close");
        if switch_tab {
            app.press_key("f2").expect("activate different tab");
        } else {
            app.press_key("f7").expect("leave route");
        }
        app.press_key("shift+f6").expect("deliver delayed close");
        if switch_tab {
            app.press("role:button[Close side chat]")
                .expect("close other tab");
        } else {
            app.press_key("f1").expect("return to parent");
        }
        app.wait_for(CHILD_INPUT).expect("original tab still open");
    }
}

#[test]
fn late_merge_ack_keeps_the_current_route() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(DelayedMerge);
    app.press(&format!("role:button[Merge back to {SOURCE}]"))
        .expect("merge");
    app.press_key("f12").expect("inspect");
    assert!(
        app.screen()
            .texts()
            .iter()
            .any(|s| s.contains("thread.merge_back"))
    );
    app.press_key("f7").expect("leave");
    app.press_key("shift+f9").expect("reply");
    app.wait_for("text:home").expect("keep navigation");
}

#[test]
fn a_reconnected_side_chat_retains_its_unsent_text_and_an_unfinished_reply_disables_bring_back() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(ReconnectDraft);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open child");
    app.wait_for(CHILD_INPUT).expect("editor");
    assert!(
        app.screen()
            .accessibility_state("role:button[Bring back]")
            .expect("bring back")
            .disabled
    );
    app.type_text(CHILD_INPUT, "across reconnect")
        .expect("draft");
    app.press_key("f9").expect("disconnect");
    app.wait_for_gone(CHILD_INPUT, WAIT).expect("old pane gone");
    app.press_key("shift+f8").expect("reconnect");
    app.wait_for(CHILD_INPUT).expect("new pane");
    app.type_text(CHILD_INPUT, "!").expect("focus");
    app.press_key("enter").expect("send");
    app.press_key("f6").expect("inspect");
    assert!(
        app.screen()
            .texts()
            .iter()
            .any(|s| s.contains("across reconnect!"))
    );
}

#[test]
fn a_late_message_rejection_restores_only_the_original_child_draft() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(DelayedRejection);
    app.press(&format!("role:button[{SIDE}]")).expect("child");
    app.wait_for(CHILD_INPUT).expect("editor");
    app.type_text(CHILD_INPUT, "old message").expect("compose");
    app.press_key("enter").expect("send");
    app.press_key("f7").expect("leave");
    app.press_key("f5").expect("release rejected write");
    app.press_key("f1").expect("return");
    app.wait_for(CHILD_INPUT).expect("editor again");
    app.press_key("ctrl+f3").expect("read original draft");
    app.wait_for("text:child draft [old message]")
        .expect("original draft restored");
    app.press_key("shift+f3").expect("inspect the parent draft");
    app.wait_for("text:parent draft []")
        .expect("parent draft untouched");
}

#[test]
fn agent_titles_avoid_unnecessary_remote_title_queries() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(OfflineMachine);
    app.wait_for("Archived fork").expect("lookups resolved");
    app.press_key("shift+f2").expect("inspect title requests");
    let log = app
        .screen()
        .texts()
        .into_iter()
        .find(|s| s.starts_with("lookups"))
        .expect("calls");
    assert!(
        log.contains("archived") && !log.contains("omitted-child"),
        "{log}"
    );
}

#[test]
fn dropping_the_composer_waiter_preserves_delivery_and_restores_only_an_untouched_refused_draft() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    for (case, edit) in [
        (DroppedSlash, false),
        (RefusedSlash, false),
        (RefusedSlash, true),
    ] {
        let mut app = start(case);
        app.press("role:button[Send message]")
            .expect("submit and dispose caller");
        if case == DroppedSlash {
            app.press_key("f4").expect("fork visible");
        }
        app.press_key("f7").expect("leave composer");
        app.press_key("shift+f3").expect("inspect original draft");
        app.wait_for("parent draft []")
            .expect("consumed while outstanding");
        if edit {
            app.press_key("shift+f7").expect("new draft");
        }
        app.press_key("shift+f9").expect("finish write");
        app.press_key("shift+f3").expect("inspect draft");
        let expected = if edit {
            "new draft"
        } else if case == RefusedSlash {
            "/btw one question"
        } else {
            ""
        };
        app.wait_for(&format!("parent draft [{expected}]"))
            .expect("correct original draft");
        if case == DroppedSlash {
            app.wait_for("Connection lost. The change may not have applied.")
                .expect("root warning after caller disposal");
            app.press_key("f12").expect("inspect writes");
            let log = app
                .screen()
                .texts()
                .into_iter()
                .find(|s| s.starts_with("raw "))
                .expect("writes");
            assert_eq!(log.matches("thread.fork").count(), 1);
            assert_eq!(log.matches("message.dispatch").count(), 1);
        }
    }
}

#[test]
fn losing_the_connection_after_leaving_the_side_chat_still_warns_once() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(LostSideMessage);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open child");
    app.wait_for(CHILD_INPUT).expect("editor");
    app.type_text(CHILD_INPUT, "possibly delivered")
        .expect("compose");
    app.press_key("enter").expect("submit");
    app.press_key("f12").expect("inspect write");
    assert!(
        app.screen()
            .texts()
            .iter()
            .any(|s| s.contains("message.dispatch"))
    );
    app.press_key("f7").expect("leave");
    app.press_key("f9").expect("disconnect");
    app.wait_for("label:Connection lost. The change may not have applied.")
        .expect("standalone warning");
    app.wait_for_gone("text:Could not send the side chat message.", WAIT)
        .expect("no failure headline");
}

#[test]
fn definite_slash_message_refusal_restores_the_draft_and_shows_the_server_reason() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(RefusedMessage);
    app.type_text(PARENT_INPUT, "/btw one question")
        .expect("parent draft");
    app.press_key("enter").expect("submit");
    app.press_key("f4").expect("publish child");
    app.wait_for("Prompt refused by server")
        .expect("thread composer validation");
    app.press_key("shift+f3").expect("read parent draft");
    app.wait_for("parent draft [/btw one question]")
        .expect("draft restored");
    app.wait_for_gone("id:toast-title", WAIT)
        .expect("no connection warning or error toast");
    app.press_key("f12").expect("read write log");
    let log = app
        .screen()
        .texts()
        .into_iter()
        .find(|s| s.starts_with("raw "))
        .expect("writes");
    assert_eq!(log.matches("thread.delete").count(), 1);
    assert!(log.contains(r#""onlyIfUnused":true"#));
}

#[test]
fn the_thread_composer_keeps_text_entered_during_a_slash_send() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(RealComposer);
    app.type_text(PARENT_INPUT, "/btw one question")
        .expect("slash");
    app.press_key("enter").expect("submit");
    app.press_key("f4").expect("publish child");
    app.type_text(PARENT_INPUT, "new text")
        .expect("edit in flight");
    app.press_key("shift+f9").expect("acknowledge message");
    app.wait_for(CHILD_INPUT).expect("side tab opened");
    app.type_text(PARENT_INPUT, "!")
        .expect("append to current editor");
    app.press_key("shift+f3").expect("read parent draft");
    app.wait_for("parent draft [new text!]")
        .expect("successful slash retained newer editor contents");
}

#[test]
fn unsent_child_drafts_stay_with_their_environment_and_follow_external_edits() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(CollidingIds);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open local child");
    app.type_text(CHILD_INPUT, "local draft")
        .expect("local edit");
    app.press_key("f5").expect("open remote child with same id");
    app.wait_for("Remote child with the same ID")
        .expect("remote subscription");
    app.type_text(CHILD_INPUT, "remote draft")
        .expect("remote edit");
    app.press_key("shift+f1")
        .expect("inspect both persisted drafts");
    app.wait_for("child drafts [local draft] [remote draft]")
        .expect("separate environment keys");
    app.press_key("f1").expect("back to local child");
    app.type_text(CHILD_INPUT, "!").expect("append locally");
    app.press_key("enter").expect("send local draft");
    app.press_key("f5").expect("back to remote");
    app.wait_for("Remote child with the same ID")
        .expect("remote active");
    app.press_key("shift+f8")
        .expect("replace persisted remote draft while mounted");
    app.type_text(CHILD_INPUT, "!")
        .expect("append to external edit");
    app.press_key("enter").expect("send remote");
    app.press_key("f6").expect("inspect writes");
    app.wait_for(r#"local writes [["message.dispatch","side","local draft!"]] · remote writes [["side","remote revision!"]]"#).expect("each socket received its scoped draft");
}

#[test]
fn a_button_start_with_a_lost_fork_reply_shows_the_warning() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(LostButtonFork);
    app.press("role:button[Side chat]")
        .expect("start an empty side chat");
    app.wait_for("label:Connection lost. The change may not have applied.")
        .expect("warn about the lost fork reply");
    assert_eq!(app.screen().matches(CHILD_INPUT), Ok(false));
    app.press_key("f6").expect("inspect commands");
    app.wait_for(r#"writes [["thread.fork",null,null]] · reads []"#)
        .expect("sent only one fork");
}

#[test]
fn retrying_a_refused_button_start_clears_the_old_reason() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(RejectFirstCommand);
    app.press("role:button[Side chat]").expect("start");
    app.wait_for("text:rejected")
        .expect("server reason in details");
    app.press("role:button[Side chat]")
        .expect("retry in the same session");
    app.wait_for_gone("text:rejected", WAIT)
        .expect("clear the old reason while retrying");
    app.press_key("f4").expect("publish the second fork");
    app.wait_for(CHILD_INPUT).expect("retry opens the child");
}

#[test]
fn a_refused_start_shows_its_reason_only_in_the_original_session() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(RejectFirstCommand);
    app.press("role:button[Side chat]").expect("start");
    app.wait_for("text:rejected")
        .expect("server reason in details");
    app.wait_for_gone("id:toast-title", WAIT)
        .expect("no global toast");
    app.press_key("shift+f8").expect("replace session");
    app.wait_for_gone("text:rejected", WAIT)
        .expect("old response hidden");
    app.wait_for("text:Previous agents")
        .expect("replacement details");
    assert!(!app.screen().shows("rejected"));
}

#[test]
fn leaving_before_the_slash_prompt_is_sent_restores_the_draft_without_a_toast() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(SlashFlip);
    app.press("role:button[Send message]").expect("fork");
    app.press_key("f7").expect("leave before shell arrives");
    app.press_key("f4").expect("publish shell");
    app.wait_for("Composer consumed command false")
        .expect("definite non-send");
    app.press_key("shift+f3").expect("inspect parent draft");
    app.wait_for("parent draft [/btw one question]")
        .expect("draft restored");
    app.wait_for_gone("id:toast-title", WAIT)
        .expect("interrupted start stays silent");
}

#[test]
fn a_submitted_slash_snapshot_cannot_consume_an_already_replaced_parent_draft() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(EditedSlash);
    app.press("role:button[Send message]")
        .expect("submit earlier snapshot");
    app.press_key("f4").expect("publish child");
    app.wait_for("Composer consumed command true")
        .expect("sent");
    app.press_key("shift+f3").expect("inspect parent draft");
    app.wait_for("parent draft [new draft]")
        .expect("newer draft retained");
}

#[test]
fn interrupting_a_button_start_keeps_the_failure_off_the_next_thread() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(Ready);
    app.press("role:button[Side chat]").expect("start");
    app.press_key("f7").expect("leave before shell arrives");
    app.press_key("f4").expect("publish child");
    app.press_key("f6").expect("inspect commands");
    app.wait_for("text:/writes .*thread.delete/")
        .expect("interrupted fork discarded");
    app.wait_for_gone("id:toast-title", WAIT)
        .expect("no global interruption toast");
    app.press_key("f1").expect("return to details");
    app.wait_for("text:Previous agents")
        .expect("original parent");
    assert!(
        !app.screen()
            .shows("Connection or selection changed. Review and try again.")
    );
}

#[test]
fn relationship_subagent_uses_the_display_title_and_stops_its_owning_run() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(ActiveAgent);
    app.wait_for("Review Agent")
        .expect("formatted subagent title");
    app.press("role:button[Stop subagent Review Agent]")
        .expect("stop subagent");
    app.press_key("f6").expect("inspect writes");
    app.wait_for(r#"writes [["subagent.stop","fork","outcome"]] · reads []"#)
        .expect("owning run targeted");
}

#[test]
fn relationship_workflow_can_expand_even_before_agents_appear() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(Workflow);
    app.wait_for("Review workflow").expect("workflow name");
    app.wait_for("text:0s").expect("initial elapsed time");
    app.wait(std::time::Duration::from_secs(2))
        .expect("advance manual clock");
    app.wait_for("text:2s").expect("live elapsed time");
    app.press("role:button[Stop workflow Review workflow]")
        .expect("stop workflow");
    app.press_key("f12").expect("inspect");
    app.wait_for(r#"raw [{"threadId":"fork","subagentId":"active-agent"}]"#)
        .expect("stop the workflow by its own ID");
    app.press("role:button[Expand Review workflow]")
        .expect("expand workflow");
    app.wait_for("No agents yet").expect("empty workflow");
    app.press("role:button[Collapse Review workflow]")
        .expect("collapse workflow");
    app.wait_for_gone("No agents yet", WAIT)
        .expect("workflow collapsed");
}

#[test]
fn relationship_hiding_applies_to_known_and_unloaded_forks_but_keeps_omitted_agents() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(HiddenRelations);
    assert!(!app.screen().shows(SOURCE));
    assert!(!app.screen().shows("Unloaded fork"));
    app.press("role:button[Previous agents]").expect("expand");
    app.wait_for("Idle child")
        .expect("omitted agent is visible");
}

#[test]
fn side_chat_footer_mounts_its_model_and_permission_controls() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(Ready);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open side chat");
    app.wait_for(CHILD_INPUT).expect("child projection mounted");
    app.wait_for("label:Permissions: Full access")
        .expect("side chat permissions picker");
    app.press("label:Permissions: Full access")
        .expect("open permissions");
    app.wait_for("text:Permissions")
        .expect("permission options");
    app.press("label:Supervised").expect("edit permissions");
    app.wait_for("label:Permissions: Supervised")
        .expect("draft mode reflected");
    app.type_text(CHILD_INPUT, "use the new mode")
        .expect("type");
    app.press_key("enter").expect("send");
    app.press_key("f6").expect("inspect writes");
    app.wait_for(r#"writes [["thread.runtime-mode.set","side","approval-required"],["message.dispatch","side","use the new mode"]] · reads []"#)
        .expect("mode and message sent to child in order");
}

#[test]
fn side_chat_clipboard_image_uses_the_shared_strip_and_can_be_removed() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(AttachmentDraft);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open side chat");
    app.wait_for(CHILD_INPUT).expect("child projection mounted");
    let mut paste = nsh_core::PasteEvent::default();
    paste.files.push(nsh_core::PastedFile::new(
        "side-photo.png",
        "image/png",
        vec![
            137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 1, 0, 0, 0, 1,
            8, 4, 0, 0, 0, 181, 28, 12, 2, 0, 0, 0, 11, 73, 68, 65, 84, 120, 218, 99, 252, 255, 31,
            0, 3, 3, 2, 0, 239, 154, 21, 139, 0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
        ],
    ));
    app.paste(CHILD_INPUT, &paste).expect("paste image");
    app.wait_for("role:button[Preview side-photo.png]")
        .expect("shared preview");
    app.press("role:button[Remove side-photo.png]")
        .expect("remove");
    app.wait_for_gone("role:button[Preview side-photo.png]", WAIT)
        .expect("strip cleared");
}

#[test]
fn workflow_phases_default_open_only_while_running_and_can_open_member_threads() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(WorkflowPhases);
    app.press("role:button[Expand Review workflow]")
        .expect("open workflow");
    app.wait_for("role:button[Collapse Inspect phase, running]")
        .expect("running phase opens");
    assert!(
        app.screen()
            .matches("role:button[Open Inspector chat]")
            .expect("inspector selector")
    );
    assert!(
        app.screen()
            .accessibility_state("role:button[Open Waiting member chat]")
            .expect("queued member")
            .disabled
    );
    assert!(
        !app.screen()
            .matches("role:button[Open Summarizer chat]")
            .expect("summarizer selector")
    );
    for (title, status) in [("Inspector", "running"), ("Waiting member", "pending")] {
        let button = format!("role:button[Open {title} chat]");
        assert_eq!(
            app.screen()
                .accessibility_description(&button)
                .expect("accessible status"),
            Some(status.to_owned())
        );
    }
    assert!(!app.screen().shows("Queued"));
    assert!(
        app.screen()
            .matches("id:workflow-member-status-dot")
            .expect("status dot selector")
    );
    app.press_key("ctrl+f6").expect("count workflow timers");
    app.wait_for("text:live elapsed timers 3")
        .expect("only running entries tick");
    assert!(!app.screen().shows("Unused"));
    app.press("role:button[Expand Summarize phase, done]")
        .expect("open completed phase");
    app.wait_for("role:button[Open Summarizer chat]")
        .expect("settled member");
    app.press("role:button[Open Inspector chat]")
        .expect("navigate to its child");
    app.wait_for("text:local/other")
        .expect("member thread selected");
    app.wait(std::time::Duration::from_secs(2))
        .expect("advance after navigation");
    assert!(!app.screen().shows("Review workflow"));
}

struct SideChatFilePicker;
impl nsh_core::picker::PickerBackend for SideChatFilePicker {
    fn pick_images(&self, _: nsh_core::picker::PickRequest) -> nsh_core::picker::PickFuture {
        unreachable!("Attach files uses the shared file picker")
    }
    fn pick_files(&self, _: nsh_core::picker::FilePickRequest) -> nsh_core::picker::FilePickFuture {
        Box::pin(std::future::ready(Ok(
            nsh_core::picker::FilePickSelection::new(vec![nsh_core::picker::PickedFile::new(
                "side-note.txt",
                "text/plain",
                nsh_core::ImageData::new(b"side".to_vec()),
            )]),
        )))
    }
}

#[test]
fn side_chat_file_picker_edits_its_own_strip_and_model_picker_writes_to_the_child() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(AttachmentDraft);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open side chat");
    app.wait_for(CHILD_INPUT).expect("child projection mounted");
    app.press("role:button[Attach files]")
        .expect("open file picker");
    app.wait_for("role:button[Remove side-note.txt]")
        .expect("file was staged in child");
    app.press("role:button[Remove side-note.txt]")
        .expect("remove file");
    app.wait_for_gone("role:button[Remove side-note.txt]", WAIT)
        .expect("file removed");
    app.press_key("shift+f5")
        .expect("script the dropped file bytes");
    app.drop_files(
        "id:side-chat-composer",
        vec!["file:///side-drop.txt".into()],
    )
    .expect("drop on child composer");
    app.wait_for("role:button[Remove side-drop.txt]")
        .expect("dropped file staged");
    app.press("role:button[Remove side-drop.txt]")
        .expect("remove dropped file");
    app.wait_for_gone("role:button[Remove side-drop.txt]", WAIT)
        .expect("drop removed");
    app.press("role:button[GPT 5.4]")
        .expect("shared model picker");
    app.press("text:Picked model").expect("pick model");
    app.wait_for("role:button[Picked model]")
        .expect("new model");
    app.press_key("escape").expect("close picker");
    app.type_text(CHILD_INPUT, "model request").expect("edit");
    app.press_key("enter").expect("send");
    app.press_key("f6").expect("inspect writes");
    app.wait_for(r#"writes [["thread.model-selection.set","side","picked-model"],["message.dispatch","side","model request"]] · reads []"#)
        .expect("both writes target the side chat");
}

#[test]
fn permissions_menu_accepts_horizontal_keyboard_navigation() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(Ready);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open side chat");
    app.wait_for(CHILD_INPUT).expect("composer");
    app.press("label:Permissions: Full access")
        .expect("open permissions");
    app.press_key("home").expect("focus first permission");
    app.press_key("right").expect("focus second permission");
    app.press_key("enter").expect("choose focused permission");
    app.wait_for("label:Permissions: Auto-accept edits")
        .expect("horizontal selection");
}

#[test]
fn side_chat_can_submit_a_staged_image_without_text() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(AttachmentSend);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open side chat");
    app.wait_for(CHILD_INPUT).expect("composer");
    app.press_key("shift+f4")
        .expect("publish staged attachment");
    app.wait_for("role:button[Remove side-picture.png]")
        .expect("attachment ready");
    app.press("role:button[Send message]")
        .expect("send attachment");
    app.wait_for_gone("role:button[Remove side-picture.png]", WAIT)
        .expect("accepted attachment removed");
    app.press_key("f12").expect("inspect the dispatch");
    let snapshot = app.screen().texts();
    let calls = snapshot
        .iter()
        .find_map(|text| text.strip_prefix("raw "))
        .expect("wire log");
    let calls: Vec<Json> = serde_json::from_str(calls).expect("dispatch JSON");
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["type"], "message.dispatch");
    assert_eq!(calls[0]["threadId"], "side");
    assert_eq!(calls[0]["text"], "");
    assert_eq!(calls[0]["attachments"][0]["id"], "stored-picture");
}

#[test]
fn managed_permission_ceiling_blocks_send_until_a_compatible_mode_is_selected() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(ManagedPermissions);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open side chat");
    app.wait_for(CHILD_INPUT).expect("composer");
    app.type_text(CHILD_INPUT, "permission test").expect("edit");
    app.wait_for("text:Acme limits threads to Supervised.")
        .expect("policy reason");
    assert!(
        app.screen()
            .accessibility_state("role:button[Send message]")
            .expect("send")
            .disabled
    );
    app.press("label:Permissions: Full access")
        .expect("open permissions");
    assert!(
        app.screen()
            .accessibility_state("label:Full access")
            .expect("restricted permission")
            .disabled
    );
    app.press("label:Supervised")
        .expect("select permitted mode");
    app.wait_for("label:Permissions: Supervised")
        .expect("mode reflected");
    assert!(
        !app.screen()
            .accessibility_state("role:button[Send message]")
            .expect("send")
            .disabled
    );
}

#[test]
fn replacing_the_session_during_an_attachment_send_keeps_the_original_draft() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    for newer_edit in [false, true] {
        let mut app = start(AttachmentReconnect);
        app.press(&format!("role:button[{SIDE}]")).expect("open");
        app.wait_for(CHILD_INPUT).expect("composer");
        app.press_key("shift+f4").expect("stage");
        app.wait_for("role:button[Remove side-picture.png]")
            .expect("attachment");
        app.type_text(CHILD_INPUT, "keep me").expect("type");
        app.press("role:button[Send message]").expect("send");
        app.press_key("ctrl+f3").expect("in-flight draft");
        app.wait_for("text:child draft []")
            .expect("send is in flight");
        assert!(
            app.screen()
                .accessibility_state("role:button[Remove side-picture.png]")
                .expect("attachment")
                .disabled
        );
        if newer_edit {
            app.type_text(CHILD_INPUT, "new draft")
                .expect("edit while the upload is in flight");
        }
        app.press_key("f9").expect("disconnect");
        app.wait_for_gone(CHILD_INPUT, WAIT).expect("old pane gone");
        app.press_key("shift+f8").expect("reconnect");
        app.wait_for(CHILD_INPUT).expect("new pane");
        app.press_key("ctrl+f2").expect("release upload check");
        app.press_key("ctrl+f3").expect("read draft");
        app.wait_for(if newer_edit {
            "text:child draft [new draft]"
        } else {
            "text:child draft [keep me]"
        })
        .expect("unsent text kept");
        app.press_key("f6").expect("writes");
        app.wait_for("text:writes [] · reads []")
            .expect("message was not sent");
        app.wait_for("role:button[Remove side-picture.png]")
            .expect("attachment kept");
    }
}

#[test]
fn staged_attachments_and_text_survive_navigation_in_the_child_draft() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(AttachmentSend);
    app.press(&format!("role:button[{SIDE}]")).expect("open");
    app.wait_for(CHILD_INPUT).expect("composer");
    app.press_key("shift+f4").expect("stage");
    app.wait_for("role:button[Remove side-picture.png]")
        .expect("attachment");
    app.type_text(CHILD_INPUT, "pending words").expect("type");
    app.press_key("f7").expect("leave");
    app.wait_for_gone(CHILD_INPUT, WAIT).expect("pane gone");
    app.press_key("f1").expect("return");
    app.wait_for(CHILD_INPUT).expect("pane back");
    app.wait_for("role:button[Remove side-picture.png]")
        .expect("attachment kept");
    app.press_key("ctrl+f3").expect("read child draft");
    app.wait_for("text:child draft [pending words]")
        .expect("text kept");
    app.press_key("shift+f3").expect("read parent draft");
    app.wait_for("text:parent draft []")
        .expect("parent untouched");
    app.press_key("f6").expect("writes");
    app.wait_for("text:writes [] · reads []").expect("no sends");
}

#[test]
fn navigating_during_a_subagent_stop_prevents_the_child_write() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(DelayedAgentStop);
    app.press("role:button[Stop subagent Review Agent]")
        .expect("stop");
    app.press_key("f6").expect("parent write");
    app.wait_for(r#"text:writes [["subagent.stop","fork","outcome"]] · reads []"#)
        .expect("parent stop in flight");
    app.press_key("f7").expect("leave");
    app.wait_for_gone("role:button[Stop subagent Review Agent]", WAIT)
        .expect("origin gone");
    app.press_key("ctrl+f2").expect("accept parent stop");
    app.wait_for("Connection or selection changed. Review and try again.")
        .expect("stop rechecked navigation before attempting the child write");
    app.press_key("f6").expect("wire after reply");
    app.wait_for(r#"text:writes [["subagent.stop","fork","outcome"]] · reads []"#)
        .expect("only the parent write");
}

#[test]
fn workflow_stop_spinner_clears_when_the_acknowledgement_arrives() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(DelayedWorkflowStop);
    app.press("role:button[Stop workflow Review workflow]")
        .expect("stop");
    app.wait_for("role:summary[Loading]")
        .expect("pending stop spinner");
    app.press_key("ctrl+f2").expect("acknowledge");
    app.wait_for_gone("role:summary[Loading]", WAIT)
        .expect("spinner cleared");
}

#[test]
fn workflow_stop_is_not_offered_without_operate_scope() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(ReadOnlyWorkflow);
    app.wait_for("text:Review workflow")
        .expect("workflow visible");
    assert!(
        !app.screen()
            .matches("role:button[Stop workflow Review workflow]")
            .expect("stop selector")
    );
    let mut app = start(ReadOnlyAgent);
    app.wait_for("role:button[Stop subagent Review Agent]")
        .expect("subagent stop");
    assert!(
        app.screen()
            .accessibility_state("role:button[Stop subagent Review Agent]")
            .expect("stop state")
            .disabled
    );
}

#[test]
fn a_failed_relationship_shows_its_status_without_elapsed_time() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(FailedAgent);
    app.press("role:button[Previous agents]")
        .expect("show failed agent");
    app.wait_for("text:Review Agent").expect("failed agent");
    app.wait_for("text:Failed").expect("failed status");
    assert!(!app.screen().shows("42s"));
}

#[test]
fn reopening_the_child_during_upload_keeps_its_shared_send_lock() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(AttachmentReconnect);
    app.press(&format!("role:button[{SIDE}]")).expect("open");
    app.wait_for(CHILD_INPUT).expect("composer");
    app.press_key("shift+f4").expect("stage");
    app.wait_for("role:button[Remove side-picture.png]")
        .expect("attachment");
    app.type_text(CHILD_INPUT, "in flight").expect("type");
    app.press("role:button[Send message]").expect("send");
    app.press_key("ctrl+f3").expect("in-flight draft");
    app.wait_for("text:child draft []")
        .expect("send in progress");
    app.press_key("f7").expect("leave");
    app.wait_for_gone(CHILD_INPUT, WAIT).expect("old pane gone");
    app.press_key("f1").expect("return");
    app.wait_for(CHILD_INPUT).expect("new pane");
    assert!(
        app.screen()
            .accessibility_state("role:button[Remove side-picture.png]")
            .expect("attachment")
            .disabled
    );
    app.press_key("ctrl+f2").expect("settle upload check");
    app.press_key("f6").expect("writes");
    app.wait_for("text:writes [] · reads []")
        .expect("stale send kept off the wire");
}

#[test]
fn a_retained_model_pick_cannot_write_after_leaving_its_parent_surface() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(AttachmentDraft);
    app.press(&format!("role:button[{SIDE}]")).expect("open");
    app.wait_for(CHILD_INPUT).expect("composer");
    app.wait_for("role:button[GPT 5.4]").expect("picker");
    app.press_key("f7").expect("leave parent");
    app.wait_for_gone(CHILD_INPUT, WAIT).expect("pane gone");
    app.press_key("ctrl+f5")
        .expect("invoke the captured picker action");
    app.wait_for("text:retained model pick Connection or selection changed. Review and try again.")
        .expect("original surface refused");
    app.press_key("f6").expect("writes");
    app.wait_for("text:writes [] · reads []")
        .expect("no model write");
}

#[test]
fn elapsed_timers_end_with_the_panel_route_and_replaced_session() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(Workflow);
    let check = |app: &mut Headless, expected: usize| {
        app.press_key("ctrl+f6").expect("count");
        app.wait_for(&format!("text:live elapsed timers {expected}"))
            .expect("live timer count");
    };
    app.wait_for("text:Review workflow").expect("workflow");
    check(&mut app, 1);
    app.press_key("ctrl+f4").expect("close lineage");
    app.wait_for_gone("text:Review workflow", WAIT)
        .expect("closed");
    check(&mut app, 0);
    app.press_key("ctrl+f4").expect("reopen lineage");
    app.wait_for("text:Review workflow")
        .expect("workflow reopens");
    check(&mut app, 1);
    app.press_key("f7").expect("navigate");
    app.wait_for_gone("text:Review workflow", WAIT)
        .expect("left");
    check(&mut app, 0);
    app.press_key("f1").expect("return");
    app.wait_for("text:Review workflow")
        .expect("workflow returns");
    check(&mut app, 1);
    app.press_key("f9").expect("disconnect");
    app.wait_for_gone("text:Review workflow", WAIT)
        .expect("old session gone");
    check(&mut app, 0);
    app.press_key("shift+f8").expect("reconnect");
    app.wait_for("text:Review workflow").expect("new session");
    check(&mut app, 1);
}

#[test]
fn lane_38_workflow_relationship_and_member_cards_release_elapsed_timers() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(WorkflowPhases);
    app.press("role:button[Expand Review workflow]")
        .expect("expand workflow");
    app.wait_for("role:button[Open Inspector chat]")
        .expect("running member");
    assert!(
        !app.screen()
            .matches("id:subagent-hover-card")
            .expect("card selector")
    );
    app.hover("role:button[Review workflow]")
        .expect("hover coordinator");
    app.wait_for("label:Inspecting the changes")
        .expect("coordinator progress");
    app.wait_for("text:Coordinator model · Review Claude")
        .expect("coordinator model and provider");
    app.wait_for("text:low")
        .expect("coordinator keeps its own model selection");
    for _ in 0..3 {
        app.hover("role:button[Open Waiting member chat]")
            .expect("hover disabled member");
        app.hover("role:button[Open Inspector chat]")
            .expect("hover running member");
    }
    app.wait_for("label:Check the API")
        .expect("running progress wins");
    app.wait_for("id:subagent-hover-card").expect("rich card");
    app.wait_for("text:Inspector model · Review Claude")
        .expect("member model and coordinator provider");
    app.wait_for("text:high").expect("workflow member effort");
    assert_eq!(app.screen().matches("label:Partial findings"), Ok(false));
    app.press_key("ctrl+f6").expect("count while hovering");
    app.wait_for("text:live elapsed timers 4")
        .expect("only the open card adds a timer");
    app.hover("role:button[Open Waiting member chat]")
        .expect("hover disabled member");
    app.wait_for("label:Pending handoff")
        .expect("disabled member still has details");
    app.press("role:button[Expand Summarize phase, done]")
        .expect("expand completed phase");
    assert_eq!(
        app.screen()
            .accessibility_description("role:button[Open Summarizer chat]"),
        Ok(Some("completed".into())),
    );
    app.hover("role:button[Open Summarizer chat]")
        .expect("hover completed member");
    app.wait_for("label:Summary delivered")
        .expect("completed result wins");
    assert_eq!(app.screen().matches("label:Summarize the API"), Ok(false));
    app.press("role:button[Collapse Review workflow]")
        .expect("collapse workflow");
    app.wait_for_gone("id:subagent-hover-card", WAIT)
        .expect("card removed");
    app.press_key("ctrl+f6").expect("count timers");
    app.wait_for("text:live elapsed timers 1")
        .expect("only coordinator row timer remains");
}

#[test]
fn lane_38_permission_shortcut_targets_the_focused_composer() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(PermissionShortcut);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open side chat");
    app.wait_for(CHILD_INPUT).expect("child projection");
    let same_mode_buttons = app
        .screen()
        .count("label:Permissions: Full access")
        .expect("permission triggers");
    assert!(same_mode_buttons > 0);
    app.type_text(OUTSIDE_INPUT, "outside draft")
        .expect("focus outside the pane");
    app.press_key("ctrl+shift+a")
        .expect("invoke the main binding");
    app.wait_for("role:menu")
        .expect("main composer opens its picker");
    assert_eq!(
        app.screen().matches("id:side-chat-permissions-popup"),
        Ok(false)
    );
    app.press_key("escape").expect("dismiss the main picker");
    app.wait_for_gone("role:menu", WAIT)
        .expect("main picker closed");
    app.type_text(CHILD_INPUT, "child draft")
        .expect("focus side composer");
    app.press_key("ctrl+shift+a")
        .expect("side composer shortcut");
    app.wait_for("id:side-chat-permissions-popup")
        .expect("side picker opens");
    app.press_key("enter").expect("select focused permission");
    app.wait_for_gone("id:side-chat-permissions-popup", WAIT)
        .expect("selection closes menu");
    assert_eq!(
        app.screen().count("label:Permissions: Full access"),
        Ok(same_mode_buttons)
    );
    assert!(
        !app.screen()
            .matches("label:Permissions: Supervised")
            .expect("other permission selector")
    );
}

#[test]
fn lane_38_native_subagent_bar_renders_in_the_timeline() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(ProviderSubagentBar);
    assert_eq!(
        (
            app.screen().matches("id:provider-subagent-bar"),
            app.screen().matches(PARENT_INPUT)
        ),
        (Ok(true), Ok(false)),
        "the native subagent bar replaces the composer",
    );
    app.press_key("enter").expect("no composer to submit");
    app.press_key("shift+f3").expect("inspect the draft store");
    app.wait_for("text:parent draft [Keep the native child draft]")
        .expect("draft preserved");
    app.press_key("f6").expect("inspect command writes");
    app.wait_for("text:writes [] · reads []")
        .expect("draft was not sent");
    app.wait_for("text:Runs on its own")
        .expect("native subagent copy");
    app.wait_for("text:Working 1s")
        .expect("runless root status");
    app.wait(std::time::Duration::from_secs(3))
        .expect("advance the test clock");
    app.wait_for("text:Working 3s")
        .expect("live elapsed status updates");
    app.press("role:button[Open parent]")
        .expect("open parent from bar");
    app.wait_for("text:local/source")
        .expect("navigate to parent");
}

#[test]
fn lane_38_app_created_subagents_and_side_chats_keep_their_composers() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    for case in [AppSubagentComposer, ProviderCreatedThread] {
        let mut app = start(case);
        app.wait_for(PARENT_INPUT)
            .expect("only provider-native subagents suppress the composer");
        assert!(
            !app.screen()
                .matches("id:provider-subagent-bar")
                .expect("bar selector")
        );
    }
    let mut app = start(PermissionShortcut);
    app.wait_for(PARENT_INPUT)
        .expect("ordinary thread can compose");
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open side chat");
    app.wait_for(CHILD_INPUT).expect("side chat can compose");
}

#[test]
fn lane_38_permission_shortcut_leaves_a_disabled_picker_closed() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(AttachmentReconnect);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open side chat");
    app.wait_for(CHILD_INPUT).expect("composer");
    app.press_key("shift+f4").expect("stage attachment");
    app.wait_for("role:button[Remove side-picture.png]")
        .expect("attachment");
    app.type_text(CHILD_INPUT, "in-flight draft")
        .expect("compose");
    app.press("role:button[Send message]")
        .expect("hold the send on its upload");
    app.press_key("ctrl+f3").expect("inspect upload lease");
    app.wait_for("text:child draft []")
        .expect("send in progress");
    app.type_text(CHILD_INPUT, "new draft")
        .expect("focus the editor during upload");
    assert!(
        app.screen()
            .accessibility_state("id:side-chat-permissions-trigger")
            .expect("disabled permission trigger")
            .disabled
    );
    app.press_key("ctrl+shift+a")
        .expect("try disabled permissions");
    app.press_key("ctrl+f3")
        .expect("inspect after shortcut dispatch");
    app.wait_for("text:child draft [new draft]")
        .expect("side input stayed active");
    assert_eq!(app.screen().count("role:menu"), Ok(0));
    assert_eq!(app.screen().count("role:menuitemradio"), Ok(0));
}

#[test]
fn lane_38_open_relationship_card_updates_and_removes_with_its_child() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(WorkflowPhases);
    app.hover("role:button[Review workflow]")
        .expect("hover coordinator");
    app.wait_for("label:Inspecting the changes")
        .expect("first progress");
    app.wait_for("label:review-worktree-branch")
        .expect("coordinator workspace");
    app.press_key("ctrl+shift+f9").expect("update progress");
    app.wait_for("label:Second progress")
        .expect("open card updates without another hover");
    assert_eq!(
        app.screen().matches("label:Inspecting the changes"),
        Ok(false)
    );
    app.press_key("ctrl+shift+f10").expect("remove coordinator");
    app.wait_for_gone("id:subagent-hover-card", WAIT)
        .expect("card removed");
    app.wait_for_gone("role:button[Review workflow]", WAIT)
        .expect("relationship removed");
}

#[test]
fn relationship_card_follows_its_agent_across_a_reorder() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(WorkflowPhases);
    app.press_key("ctrl+alt+f4").expect("add second workflow");
    app.wait_for("role:button[Second workflow]")
        .expect("second coordinator");
    let row_order = |app: &Headless| {
        app.screen()
            .texts()
            .into_iter()
            .filter(|text| matches!(*text, "Review workflow" | "Second workflow"))
            .take(2)
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    assert_eq!(row_order(&app), ["Review workflow", "Second workflow"]);
    app.hover("role:button[Review workflow]")
        .expect("hover first coordinator");
    app.wait_for("id:subagent-hover-card >> label:Inspecting the changes")
        .expect("initial progress");

    app.press_key("ctrl+alt+f5")
        .expect("move the newer workflow to the top");
    assert_eq!(row_order(&app), ["Second workflow", "Review workflow"]);
    app.press_key("ctrl+alt+f1")
        .expect("update the first coordinator");

    assert_eq!(app.screen().count("id:subagent-hover-card"), Ok(1));
    assert_eq!(
        app.screen()
            .matches("id:subagent-hover-card >> label:Workflow progress updated"),
        Ok(true)
    );
    assert_eq!(
        app.screen()
            .matches("id:subagent-hover-card >> label:Second workflow"),
        Ok(false)
    );
}

#[test]
fn active_agent_paging_shows_six_then_twelve_more_at_a_time() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(ManyAgents);
    let check_rows = |app: &Headless, shown| {
        for number in 1..=19 {
            let selector = format!("role:button[Active agent {number:02}]");
            assert_eq!(
                app.screen().matches(&selector),
                Ok(number <= shown),
                "{selector}"
            );
        }
    };

    check_rows(&app, 6);
    app.press("role:button[Show 12 more]").expect("first page");
    check_rows(&app, 18);
    app.press("role:button[Show 1 more]").expect("last page");
    check_rows(&app, 19);
    assert_eq!(app.screen().matches("role:button[Show 1 more]"), Ok(false));
}

#[test]
fn lane_38_open_workflow_member_card_updates_without_coordinator_workspace() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(WorkflowPhases);
    app.press("role:button[Expand Review workflow]")
        .expect("expand");
    app.hover("role:button[Open Inspector chat]")
        .expect("hover member");
    app.wait_for("label:Check the API")
        .expect("first member progress");
    assert_eq!(
        app.screen().matches("label:review-worktree-branch"),
        Ok(false)
    );
    app.press_key("ctrl+shift+f9")
        .expect("update member progress");
    app.wait_for("label:Inspect the revised API")
        .expect("open member card follows the update");
    app.press_key("ctrl+shift+f10").expect("remove coordinator");
    app.wait_for_gone("id:subagent-hover-card", WAIT)
        .expect("member card removed");
    app.wait_for_gone("role:button[Open Inspector chat]", WAIT)
        .expect("member removed");
}

#[test]
fn lane_38_permission_shortcut_escape_returns_focus_and_can_toggle() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(PermissionShortcut);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open side chat");
    app.wait_for(CHILD_INPUT).expect("composer");
    app.type_text(CHILD_INPUT, "draft")
        .expect("focus side composer");
    app.press_key("ctrl+shift+a").expect("open by shortcut");
    app.wait_for("id:side-chat-permissions-popup")
        .expect("shortcut opens");
    // A horizontal move proves keyboard focus reached the menu before Escape.
    app.press_key("left").expect("move from the checked item");
    app.wait_for("text:Auto").expect("adjacent mode preview");
    app.press_key("escape").expect("escape");
    app.wait_for_gone("id:side-chat-permissions-popup", WAIT)
        .expect("Escape closes it");
    app.press_key("space")
        .expect("activate the returned trigger");
    app.wait_for("id:side-chat-permissions-popup")
        .expect("focus returned to the side trigger");
    app.press_key("ctrl+shift+a").expect("toggle while open");
    app.wait_for_gone("id:side-chat-permissions-popup", WAIT)
        .expect("second shortcut closes it");
}

#[test]
fn lane_38_shortcut_skips_a_disabled_checked_permission() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(ManagedPermissions);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open side chat");
    app.wait_for(CHILD_INPUT).expect("composer");
    app.type_text(CHILD_INPUT, "draft")
        .expect("focus side composer");
    app.press_key("ctrl+shift+a").expect("open by shortcut");
    app.wait_for("id:side-chat-permissions-popup")
        .expect("permissions opened");
    assert!(
        app.screen()
            .accessibility_state("label:Full access")
            .expect("checked item")
            .disabled
    );
    app.wait_for("text:Supervised")
        .expect("first enabled permission focused");
    app.press_key("enter")
        .expect("select the enabled permission");
    app.wait_for("label:Permissions: Supervised")
        .expect("selected");
}

#[test]
fn lane_38_archived_provider_subagent_shows_the_bar_instead_of_the_composer() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(ArchivedProviderSubagent);
    app.wait_for("id:provider-subagent-bar")
        .expect("archived provider-native child bar");
    assert_eq!(app.screen().matches(PARENT_INPUT), Ok(false));
}

#[test]
fn lane_38_completed_workflow_survives_progress_model_and_waiting_updates() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(WorkflowPhases);
    app.wait_for("role:button[Review workflow]")
        .expect("running coordinator");
    app.press_key("ctrl+alt+f1").expect("update progress");
    app.press_key("ctrl+alt+f2").expect("update model");
    app.press_key("ctrl+alt+f6").expect("mark waiting");
    app.wait_for("text:Waiting")
        .expect("waiting update reached the row");
    app.press_key("ctrl+alt+f3")
        .expect("complete after live updates");
    open_completed_workflows(&mut app, &["Review workflow"]);
}

#[test]
fn lane_38_workflow_can_complete_immediately_after_progress() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(WorkflowPhases);
    app.wait_for("role:button[Review workflow]")
        .expect("running coordinator");
    app.press_key("ctrl+alt+f1").expect("update progress");
    app.press_key("ctrl+alt+f3")
        .expect("complete after progress");
    open_completed_workflows(&mut app, &["Review workflow"]);
}

#[test]
fn lane_38_completed_workflow_dismisses_its_open_card() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(WorkflowPhases);
    app.hover("role:button[Review workflow]")
        .expect("hover coordinator");
    app.wait_for("label:Inspecting the changes")
        .expect("initial card");
    app.press_key("ctrl+alt+f1").expect("update progress");
    app.wait_for("label:Workflow progress updated")
        .expect("updated card");
    app.press_key("ctrl+alt+f2").expect("update model");
    app.wait_for("text:renamed-model · Review Claude")
        .expect("updated model");
    app.press_key("ctrl+alt+f6").expect("mark waiting");
    app.wait_for("text:Waiting").expect("waiting status");
    app.press_key("ctrl+alt+f3")
        .expect("complete with open card");
    app.wait_for_gone("id:subagent-hover-card", WAIT)
        .expect("card closed");
    open_completed_workflows(&mut app, &["Review workflow"]);
    app.hover("role:button[Review workflow]")
        .expect("hover completed row");
    app.wait_for("label:Final verdict")
        .expect("completed card shows the result");
}

#[test]
fn lane_38_workflow_removed_after_a_status_update_loses_its_row_and_card() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(WorkflowPhases);
    app.hover("role:button[Review workflow]")
        .expect("hover coordinator");
    app.wait_for("id:subagent-hover-card").expect("card");
    app.press_key("ctrl+alt+f6").expect("mark waiting");
    app.wait_for("text:Waiting")
        .expect("waiting update reached the row");
    app.press_key("ctrl+shift+f10")
        .expect("remove waiting coordinator");
    app.wait_for_gone("role:button[Review workflow]", WAIT)
        .expect("row removed");
    app.wait_for_gone("id:subagent-hover-card", WAIT)
        .expect("card closed");
    app.press("role:button[Previous agents]")
        .expect("show previous agents");
    assert_eq!(
        app.screen().matches("role:button[Review workflow]"),
        Ok(false)
    );
}

#[test]
fn lane_38_two_workflows_can_complete_in_one_projection_update() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(WorkflowPhases);
    app.wait_for("role:button[Review workflow]")
        .expect("first coordinator");
    app.press_key("ctrl+alt+f4").expect("add second workflow");
    app.wait_for("role:button[Second workflow]")
        .expect("second coordinator");
    app.press_key("ctrl+alt+f1").expect("update first workflow");
    app.press_key("ctrl+alt+f6")
        .expect("mark first workflow waiting");
    app.wait_for("text:Waiting")
        .expect("waiting update reached the row");
    app.press_key("ctrl+alt+f3")
        .expect("complete both workflows");
    open_completed_workflows(&mut app, &["Review workflow", "Second workflow"]);
}

fn open_completed_workflows(app: &mut Headless, titles: &[&str]) {
    for title in titles {
        app.wait_for_gone(&format!("role:button[{title}]"), WAIT)
            .expect("completed workflow left the active list");
    }
    app.press("role:button[Previous agents]")
        .expect("show previous agents");
    for title in titles {
        app.wait_for(&format!("role:button[{title}]"))
            .expect("completed workflow appears among previous agents");
    }
}

#[test]
fn lane_38_permission_shortcut_on_delete_side_chat_keeps_both_menus_closed() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(PermissionShortcut);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open side chat");
    app.wait_for(CHILD_INPUT).expect("side composer");
    app.type_text(CHILD_INPUT, "draft")
        .expect("focus side composer");
    app.press_key("shift+tab").expect("move to pane header");
    app.press_key("shift+tab")
        .expect("move to Delete side chat");
    app.press_key("ctrl+shift+a")
        .expect("invoke permissions from the header");
    assert_eq!(app.screen().count("role:menu"), Ok(0));
    app.press_key("space").expect("activate Delete side chat");
    app.wait_for("text:This permanently clears its conversation history.")
        .expect("Delete side chat held keyboard focus");
}

#[test]
fn lane_38_main_permission_shortcut_works_after_focus_leaves_the_side_pane() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(PermissionShortcut);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open side chat");
    app.wait_for(CHILD_INPUT).expect("side composer");
    app.type_text(CHILD_INPUT, "side draft")
        .expect("focus side composer");
    app.type_text(OUTSIDE_INPUT, "outside draft")
        .expect("leave the pane");
    app.press_key("ctrl+shift+a")
        .expect("invoke the main binding");
    app.wait_for("role:menu").expect("main menu opens");
    assert_eq!(
        app.screen().matches("id:side-chat-permissions-popup"),
        Ok(false)
    );
}

#[test]
fn lane_38_permissions_menu_previews_the_managed_policy_denial() {
    let _lock = FIXTURE.lock().unwrap_or_else(|e| e.into_inner());
    let mut app = start(ManagedPermissions);
    app.press(&format!("role:button[{SIDE}]"))
        .expect("open side chat");
    app.wait_for(CHILD_INPUT).expect("side composer");
    app.type_text(CHILD_INPUT, "draft")
        .expect("focus side composer");
    app.press_key("ctrl+shift+a")
        .expect("open the permissions menu");
    app.wait_for("id:side-chat-permissions-popup >> text:Supervised")
        .expect("enabled permission focused");
    app.hover("id:side-chat-permissions-popup >> label:Full access")
        .expect("preview the disabled mode");
    app.wait_for("id:side-chat-permissions-popup >> text:Acme limits threads to Supervised.")
        .expect("the menu itself explains the denial");
}
