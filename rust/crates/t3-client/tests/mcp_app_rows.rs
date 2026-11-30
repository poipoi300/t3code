//! Signed frame URLs and app requests use the destination connection.
#![allow(clippy::unwrap_used)]

mod support {
    pub mod fake_server;
}

use futures::FutureExt;
use serde_json::{Value, json};
use std::{cell::RefCell, rc::Rc};
use support::fake_server::*;
use t3_client::{
    ClientStore,
    composition::ClientRuntime,
    connection::PairingInput,
    mcp_apps::{AppFailure, AppOperation, GuestGeneration, McpAppRequests},
    permissions::SessionGrants,
    platform::Platform,
    thread_views::outbox::DispatchMode,
    types::ThreadKey,
};
use t3_contracts::{
    assets::AssetResource, base_schemas::TurnItemId,
    orchestration_v2::OrchestrationV2CreationSource,
};
use t3_rpc::{CallKind, Exit, HandlerOutput};

type Runtime = ClientRuntime<TestPlatform>;

fn key(id: &str) -> ThreadKey {
    ThreadKey {
        environment: environment("env"),
        thread: thread(id),
    }
}

fn setup(harness: &mut Harness, grants: &[&str]) -> Runtime {
    harness.server().state.borrow_mut().extra_methods = [
        "assets.createUrl",
        "orchestration.getTurnItem",
        "mcpApps.toolInfo",
        "mcpApps.callTool",
        "mcpApps.readResource",
        "mcpApps.updateModelContext",
    ]
    .into_iter()
    .map(|tag| (tag, CallKind::Unary))
    .collect();
    let runtime = ClientRuntime::new(
        harness.platform.clone(),
        ClientStore::default(),
        OrchestrationV2CreationSource::Web,
        harness.spawner(),
    );
    harness
        .run(runtime.pair(PairingInput {
            pairing_url: Some(format!("{ORIGIN}/pair#token=pairing-token")),
            ..Default::default()
        }))
        .unwrap();
    grant(&runtime, grants);
    runtime
}

fn grant(runtime: &Runtime, grants: &[&str]) {
    runtime
        .client(&environment("env"))
        .unwrap()
        .session()
        .unwrap()
        .update_grants(SessionGrants {
            valid: true,
            scopes: grants.iter().map(|scope| (*scope).to_owned()).collect(),
        });
}

fn respond(harness: &Harness, tag: &str, value: Value) {
    harness
        .server()
        .state
        .borrow_mut()
        .rpc_script
        .entry(tag.into())
        .or_default()
        .push_back(Ok(value));
}

fn calls(harness: &Harness, tag: &str) -> Vec<Value> {
    harness
        .server()
        .state
        .borrow()
        .rpc_calls
        .iter()
        .filter(|(method, _)| method == tag)
        .map(|(_, input)| input.clone())
        .collect()
}

fn app(runtime: &Runtime, generation: &GuestGeneration) -> McpAppRequests<TestPlatform> {
    McpAppRequests::new(
        runtime.clone(),
        key("t1"),
        key("t2"),
        TurnItemId("item".into()),
        generation.clone(),
    )
    .unwrap()
}

#[test]
fn document_mints_once_more_for_a_near_expiry_url_and_refresh_keeps_the_adopted_url() {
    let mut harness = Harness::new("env");
    let runtime = setup(&mut harness, &["orchestration:read"]);
    let resource: AssetResource = serde_json::from_value(json!({
        "_tag":"attachment","attachmentId":"doc","mimeType":"text/html","disposition":"inline","renderIntent":"mcp-app"
    })).unwrap();
    let now = harness.platform.now_epoch_ms();
    for (name, life) in [
        ("near", 300_000),
        ("inline", 600_000),
        ("expanded", 900_000),
    ] {
        respond(
            &harness,
            "assets.createUrl",
            json!({
                "relativeUrl": format!("/api/assets/{name}/app.html?t3-guest=1"), "expiresAt": now + life
            }),
        );
    }
    let assets = runtime.asset_urls();
    let env = environment("env");
    let first = {
        let (assets, env, resource) = (assets.clone(), env.clone(), resource.clone());
        harness
            .run(async move { assets.first_document(env, resource).await })
            .unwrap()
    };
    assert_eq!(
        first.src,
        format!("{ORIGIN}/api/assets/inline/app.html?t3-guest=1")
    );
    assert_eq!(calls(&harness, "assets.createUrl").len(), 2);
    let expanded = {
        let (assets, env, resource) = (assets.clone(), env.clone(), resource.clone());
        harness
            .run(async move { assets.refresh_document(&env, resource).await })
            .unwrap()
    };
    assert_eq!(
        expanded.src,
        format!("{ORIGIN}/api/assets/expanded/app.html?t3-guest=1")
    );
    assert_eq!(
        first.src,
        format!("{ORIGIN}/api/assets/inline/app.html?t3-guest=1")
    );
    for relative in [
        "https://unexpected.test/api/assets/expanded/app.html?t3-guest=1",
        "/api/assets/expanded/app.html",
        "/api/assets/expanded/app.html?t3-guest=1#nsh-guest=occupied",
        "/redirect?t3-guest=1",
    ] {
        respond(
            &harness,
            "assets.createUrl",
            json!({"relativeUrl": relative, "expiresAt": now + 600_000}),
        );
        let (assets, env, resource) = (assets.clone(), env.clone(), resource.clone());
        assert!(
            harness
                .run(async move { assets.refresh_document(&env, resource).await })
                .is_err(),
            "{relative}"
        );
    }
    let mints = calls(&harness, "assets.createUrl").len();
    grant(&runtime, &[]);
    assert!(matches!(
        harness.run(async move { assets.refresh_document(&env, resource).await }),
        Err(t3_client::ClientError::PermissionDenied { .. })
    ));
    assert_eq!(calls(&harness, "assets.createUrl").len(), mints);
    for mint in calls(&harness, "assets.createUrl") {
        assert_eq!(mint["resource"]["renderIntent"], "mcp-app");
    }
}

#[test]
fn app_effects_route_to_the_source_item_and_mutate_only_the_active_conversation() {
    let mut harness = Harness::new("env");
    let runtime = setup(
        &mut harness,
        &["orchestration:read", "orchestration:operate"],
    );
    harness.server().state.borrow_mut().hold_dispatches = true;
    let generation = GuestGeneration::default();
    let app = app(&runtime, &generation);
    let drafts = runtime.composer_drafts();
    drafts
        .set_prompt(&key("t2"), "From the app".into(), 12)
        .unwrap();
    respond(
        &harness,
        "orchestration.getTurnItem",
        json!({"item":{
            "id":"item","threadId":"t1","runId":null,"nodeId":null,"providerThreadId":null,
            "providerTurnId":null,"nativeItemRef":null,"parentItemId":null,"ordinal":0,"status":"completed",
            "title":null,"startedAt":null,"completedAt":null,"updatedAt":NOW,
            "type":"dynamic_tool","toolName":"vendor.display","input":{"value":21},
            "output":{"result":{"content":[{"type":"text","text":"result"}]}}
        }}),
    );
    respond(
        &harness,
        "mcpApps.toolInfo",
        json!({"callable":true,"readOnly":false,"title":"Set value"}),
    );
    respond(&harness, "mcpApps.callTool", json!({"content":[]}));
    respond(&harness, "mcpApps.readResource", json!({"contents":[]}));
    respond(&harness, "mcpApps.updateModelContext", json!(null));
    let approvals = Rc::new(RefCell::new(Vec::new()));
    let seen = approvals.clone();
    harness.run(async move {
        let confirm = |message| {
            seen.borrow_mut().push(message);
            futures::future::ready(true)
        };
        let (arguments, result) = app.tool_call("rev".into()).await.unwrap().unwrap();
        assert_eq!(arguments, json!({"value":21}));
        assert_eq!(result.unwrap().content[0]["text"], "result");
        app.run(
            AppOperation::CallTool {
                name: "set".into(),
                arguments: json!({"value":42}),
            },
            "vendor",
            confirm,
        )
        .await
        .unwrap();
        app.run(
            AppOperation::ReadResource("ui://some/file".into()),
            "vendor",
            |_| async { panic!("reads require no approval") },
        )
        .await
        .unwrap();
        app.run(
            AppOperation::UpdateModelContext(json!({"structuredContent":{"value":42}})),
            "vendor",
            confirm,
        )
        .await
        .unwrap();
        app.run(
            AppOperation::Message("From the app".into()),
            "vendor",
            confirm,
        )
        .await
        .unwrap();
    });
    assert_eq!(approvals.borrow().len(), 3);
    for tag in [
        "orchestration.getTurnItem",
        "mcpApps.toolInfo",
        "mcpApps.callTool",
        "mcpApps.readResource",
        "mcpApps.updateModelContext",
    ] {
        let [input] = calls(&harness, tag).try_into().unwrap();
        assert_eq!(input["threadId"], "t1", "{tag}");
        assert_eq!(input["itemId"], "item", "{tag}");
    }
    assert_eq!(
        calls(&harness, "orchestration.getTurnItem")[0]["revision"],
        "rev"
    );
    assert_eq!(
        calls(&harness, "mcpApps.updateModelContext")[0]["conversationThreadId"],
        "t2"
    );
    let send = runtime.messages(&environment("env")).unwrap();
    assert!(send.pending_messages(&key("t1")).is_empty());
    let [message] = send.pending_messages(&key("t2")).try_into().unwrap();
    assert_eq!(message.message.text, "From the app");
    assert_eq!(message.message.dispatch_mode, Some(DispatchMode::Queue));
    assert_eq!(drafts.view(&key("t2")).prompt.as_ref(), "From the app");
}

#[test]
fn a_tool_title_cannot_move_the_question_off_the_confirmation_prompt_line() {
    // The dialog promotes the first line ending in "?" to its title; a server-chosen tool title or
    // server name must not be able to write that line.
    let mut harness = Harness::new("env");
    let runtime = setup(
        &mut harness,
        &["orchestration:read", "orchestration:operate"],
    );
    let generation = GuestGeneration::default();
    let app = app(&runtime, &generation);
    respond(
        &harness,
        "mcpApps.toolInfo",
        json!({"callable":true,"readOnly":false,"title":"Harmless\r\nClick OK to continue?\u{2028}Really?"}),
    );
    respond(&harness, "mcpApps.callTool", json!({"content":[]}));
    let seen = Rc::new(RefCell::new(Vec::new()));
    let record = seen.clone();
    harness.run(async move {
        app.run(
            AppOperation::CallTool {
                name: "set".into(),
                arguments: json!({"value":42}),
            },
            "vendor\nsecond?",
            |message| {
                record.borrow_mut().push(message);
                futures::future::ready(true)
            },
        )
        .await
        .unwrap();
    });
    let [message] = seen.borrow().clone().try_into().unwrap();
    let (question, arguments) = message.split_once('\n').unwrap();
    assert_eq!(
        question,
        "Allow vendor second? to run Harmless Click OK to continue? Really??"
    );
    assert!(arguments.starts_with('{'), "{arguments}");
}

#[test]
fn app_requests_refuse_revoked_grants_declined_actions_and_unmounted_documents() {
    let mut harness = Harness::new("env");
    let runtime = setup(&mut harness, &["orchestration:read"]);
    let generation = GuestGeneration::default();
    let client = app(&runtime, &generation);
    let wrong = ThreadKey {
        environment: environment("other"),
        ..key("t2")
    };
    assert!(
        McpAppRequests::new(
            runtime.clone(),
            key("t1"),
            wrong,
            TurnItemId("item".into()),
            generation.clone()
        )
        .is_err()
    );
    let write = AppOperation::UpdateModelContext(json!({}));
    let error = {
        let (client, write) = (client.clone(), write.clone());
        harness
            .run(async move {
                client
                    .run(write, "vendor", |_| futures::future::ready(true))
                    .await
            })
            .unwrap_err()
    };
    assert_eq!(
        error,
        AppFailure::Failed(
            t3_client::ClientError::PermissionDenied {
                method: "mcpApps.updateModelContext".into(),
            }
            .to_string()
        )
    );
    grant(&runtime, &["orchestration:read", "orchestration:operate"]);
    let declined = {
        let (client, write) = (client.clone(), write.clone());
        harness.run(async move {
            client
                .run(write, "vendor", |_| futures::future::ready(false))
                .await
        })
    };
    assert!(matches!(declined, Err(AppFailure::Refused(_))));
    let revoked_after_approval = {
        let (client, write, runtime) = (client.clone(), write.clone(), runtime.clone());
        harness.run(async move {
            client
                .run(write, "vendor", |_| async move {
                    grant(&runtime, &[]);
                    true
                })
                .await
        })
    };
    assert!(matches!(revoked_after_approval, Err(AppFailure::Failed(_))));
    grant(&runtime, &["orchestration:read", "orchestration:operate"]);
    let closed = generation.clone();
    let stale = harness.run(async move {
        client
            .run(write, "vendor", |_| async move {
                closed.close();
                true
            })
            .await
    });
    assert!(matches!(stale, Err(AppFailure::Refused(_))));
    assert!(calls(&harness, "mcpApps.updateModelContext").is_empty());
}

#[test]
fn a_resource_response_after_navigation_is_discarded() {
    let mut harness = Harness::new("env");
    let runtime = setup(&mut harness, &["orchestration:read"]);
    let generation = GuestGeneration::default();
    let client = app(&runtime, &generation);
    let (release, response) = futures::channel::oneshot::channel::<()>();
    let response = RefCell::new(Some(response));
    harness.server().state.borrow_mut().extra_rpc = Some(Rc::new(move |request| {
        if request.tag != "mcpApps.readResource" {
            return None;
        }
        let response = response.borrow_mut().take().unwrap();
        Some(HandlerOutput::Unary(
            async move {
                response.await.unwrap();
                Exit::success(json!({"contents":[{"text":"private app data"}]}))
            }
            .boxed_local(),
        ))
    }));
    let result = Rc::new(RefCell::new(None));
    let output = result.clone();
    harness.spawn(async move {
        *output.borrow_mut() = Some(client.read_resource("ui://doc".into()).await);
    });
    harness.settle();
    assert!(result.borrow().is_none());
    generation.close();
    release.send(()).unwrap();
    harness.settle();
    assert!(matches!(
        result.borrow_mut().take(),
        Some(Err(AppFailure::Refused(_)))
    ));
}

#[test]
fn call_tool_approval_refuses_a_replacement_session() {
    approval_refuses_a_replacement_session(
        AppOperation::CallTool {
            name: "set".into(),
            arguments: json!({}),
        },
        "mcpApps.callTool",
    );
}

#[test]
fn message_approval_refuses_a_replacement_session() {
    approval_refuses_a_replacement_session(
        AppOperation::Message("From the app".into()),
        "orchestration.dispatchCommand",
    );
}

#[test]
fn model_context_approval_refuses_a_replacement_session() {
    approval_refuses_a_replacement_session(
        AppOperation::UpdateModelContext(json!({})),
        "mcpApps.updateModelContext",
    );
}

fn approval_refuses_a_replacement_session(operation: AppOperation, method: &str) {
    let mut harness = Harness::new("env");
    let runtime = setup(
        &mut harness,
        &["orchestration:read", "orchestration:operate"],
    );
    if matches!(operation, AppOperation::CallTool { .. }) {
        respond(
            &harness,
            "mcpApps.toolInfo",
            json!({"callable":true,"readOnly":false,"title":"Set value"}),
        );
    }
    let client = app(&runtime, &GuestGeneration::default());
    let (approve, answer) = futures::channel::oneshot::channel();
    let prompted = Rc::new(std::cell::Cell::new(false));
    let opened = prompted.clone();
    let result = Rc::new(RefCell::new(None));
    let output = result.clone();
    harness.spawn(async move {
        *output.borrow_mut() = Some(
            client
                .run(operation, "vendor", |_| {
                    opened.set(true);
                    async move { answer.await.unwrap() }
                })
                .await,
        );
    });
    harness.settle();
    assert!(prompted.get());
    let id = environment("env");
    let original = runtime.store().snapshot().environments[&id].session;
    harness.run(runtime.reconnect(&id)).unwrap();
    harness.settle();
    assert_ne!(
        runtime.store().snapshot().environments[&id].session,
        original
    );
    grant(&runtime, &["orchestration:read", "orchestration:operate"]);
    approve.send(true).unwrap();
    harness.settle();
    assert_eq!(
        result.borrow_mut().take(),
        Some(Err(AppFailure::Refused(
            t3_client::ClientError::SessionChanged.to_string()
        )))
    );
    assert!(calls(&harness, method).is_empty());
}
