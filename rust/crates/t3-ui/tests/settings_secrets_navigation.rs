//! The Secrets page under the route policy the client publishes and the URL state `App`
//! installs, so a route guard that closes the page is seen. `App`'s router serves settings only
//! to a native host client, so this mounts what it mounts: `screen_for` inside the command
//! palette.

#![cfg(not(target_arch = "wasm32"))]

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use futures::{
    FutureExt, StreamExt, channel::mpsc, future::LocalBoxFuture, stream::LocalBoxStream,
};
use nsh_core::prelude::*;
use nsh_engine::{EngineConfig, Root};
use nsh_testing::Headless;
use serde_json::json;
use t3_client::{
    ClientStore,
    composition::{ClientRuntime, Spawner},
    testing::{
        FakePlatform,
        environment::{EnvironmentPlatform, FakeEnvironment},
    },
};
use t3_ui::{
    i18n::Text,
    runtime::{Rt, host::Choice},
    screens::{palette, settings::shell},
    state::{
        nav::{Navigator, Route},
        panels::Panels,
        url::{Location, UrlClient, UrlRequest, UrlSnapshot, UrlState},
    },
    theme,
};

/// The host's address history as `t3-platform` keeps it: every snapshot carries the policy the
/// client last handed the platform.
struct History {
    host: FakePlatform,
    entries: RefCell<Vec<String>>,
    index: Cell<usize>,
    changes: RefCell<Option<mpsc::UnboundedSender<UrlSnapshot>>>,
    path: Signal<String>,
}

impl History {
    fn snapshot(&self) -> UrlSnapshot {
        let index = self.index.get();
        UrlSnapshot {
            path: self.entries.borrow()[index].clone(),
            history_index: index as u64,
            entry_key: None,
            can_go_back: index > 0,
            can_go_forward: index + 1 < self.entries.borrow().len(),
            policy: self.host.route_policies().last().copied(),
        }
    }
}

impl UrlClient for History {
    fn watch(&self) -> LocalBoxStream<'static, UrlSnapshot> {
        let (sender, receiver) = mpsc::unbounded();
        sender
            .unbounded_send(self.snapshot())
            .expect("the receiver is held");
        *self.changes.borrow_mut() = Some(sender);
        receiver.boxed_local()
    }

    fn navigate(&self, request: UrlRequest) -> LocalBoxFuture<'static, Result<(), Text>> {
        let index = self.index.get();
        match request {
            UrlRequest::Push(path) => {
                let mut entries = self.entries.borrow_mut();
                entries.truncate(index + 1);
                entries.push(path);
                self.index.set(index + 1);
            }
            UrlRequest::Replace(path) => self.entries.borrow_mut()[index] = path,
            UrlRequest::Go(_) | UrlRequest::CloseModal(_) => {
                panic!("these journeys only push and replace")
            }
        }
        let snapshot = self.snapshot();
        self.path.set(snapshot.path.clone());
        if let Some(changes) = &*self.changes.borrow() {
            let _ = changes.unbounded_send(snapshot);
        }
        futures::future::ready(Ok(())).boxed_local()
    }
}

#[derive(Clone, PartialEq, Props)]
struct AppProps {
    launch: String,
}

#[component]
fn Workspace(props: AppProps) -> impl IntoElement {
    theme::install(&theme::ThemeChoice::default());
    let owner = Owner::current();
    let spawner: Spawner = Rc::new(move |future| {
        owner.run(|| {
            spawn(future);
        })
    });
    let server = FakeEnvironment::new("machine", spawner.clone());
    server.set_shell(t3_client::testing::environment::shell(&[]));
    server.set_permissions(&["orchestration:read", "settings:write", "providers:manage"]);
    server.edit_config(|config| {
        config["secretProviderSettings"] = json!(true);
        config["settings"]["secretProviders"] = json!({"personal":{
            "kind":"one_password","label":"Personal","config":{"account":"acct"}}});
    });
    let platform = server.platform();
    let host = platform.fake.clone();
    let store = ClientStore::default();
    let client = ClientRuntime::new(
        platform,
        store.clone(),
        t3_contracts::orchestration_v2::OrchestrationV2CreationSource::Web,
        spawner.clone(),
    );
    provide_context(Rt::new(store, Rc::new(client.clone()), Choice::Client));
    let ready = signal(false);
    {
        let client = client.clone();
        let pairing = server.pairing();
        spawner(
            async move {
                // Paired first, so the restore publishes a signed-in policy, as for a returning
                // user: `host::start` restores before the app reads its address.
                client.pair(pairing).await.expect("pair fake");
                client.restore().await.expect("restore");
                ready.set(true);
            }
            .boxed_local(),
        );
    }
    let path = signal(String::new());
    let mounted = stored(Some((client, host, props.launch)));
    view()
        .w_full()
        .h_full()
        .child(text(move || format!("Href {}", path.get())))
        .child(dynamic(move || {
            if !ready.get() {
                return None;
            }
            let (client, host, launch) = mounted.with(Option::take)?;
            Some(untracked(|| mount_settings(&client, host, launch, path)))
        }))
}

fn mount_settings(
    client: &ClientRuntime<EnvironmentPlatform>,
    host: FakePlatform,
    launch: String,
    path: Signal<String>,
) -> AnyElement {
    let history = Rc::new(History {
        host,
        entries: RefCell::new(vec![launch.clone()]),
        index: Cell::new(0),
        changes: RefCell::default(),
        path,
    });
    let policy = history.snapshot().policy;
    assert!(policy.is_some(), "the client published its route policy");
    let location = Location::resolve(&launch, policy);
    path.set(location.href());
    let nav = Navigator::new(location.route.clone());
    provide_context(nav);
    UrlState::install(location, nav, history);
    let keys = t3_ui::keys::install(Panels::new(), signal(None));
    let controller = palette::palette_controller();
    keys.register(t3_ui::keys::bindings::Scope {
        commands: controller.command_handlers(),
        when: Rc::new(move |_| controller.is_mounted()),
        ..Default::default()
    });
    let client = client.clone();
    let route = computed(move || nav.top());
    let page = dynamic(move || {
        let route = route.get();
        untracked(|| match route {
            Route::Settings(page) => shell::screen_for(page, &client),
            _ => view().into_element(),
        })
    });
    t3_ui::keys::bindings::keyboard_events(keys, palette::command_palette(page)).into_element()
}

fn start(launch: &str) -> Headless {
    let mut config = EngineConfig {
        ui_sets: t3_ui::registries(),
        viewport: size(px(1280.), px(900.)),
        ..EngineConfig::new(Root::new::<Workspace>({
            let launch = launch.to_owned();
            move || AppProps {
                launch: launch.clone(),
            }
        }))
    };
    config.environment.os = nsh_core::platform::Os::Linux;
    config.environment.idiom = nsh_core::platform::Idiom::Desktop;
    let mut app = Headless::start(config).expect("the workspace mounts");
    app.wait_for("role:navigation[Settings sections]")
        .expect("the settings shell");
    app
}

/// The page itself, still at its address once navigation has settled.
fn on_secrets(app: &mut Headless) {
    app.wait_for("role:button[Add provider]")
        .expect("the secrets page");
    app.settle();
    let texts = app.screen().texts();
    assert!(
        texts
            .iter()
            .any(|text| text.starts_with("Href /settings/secrets")),
        "{texts:?}"
    );
}

#[test]
fn the_settings_sidebar_opens_the_secrets_page() {
    let mut app = start("/settings/general");
    app.settle();
    app.press_key("f9").expect("probe");
    app.settle();
    app.wait_for("role:button[Secrets]").expect("sidebar entry");
    app.press("role:button[Secrets]").expect("open secrets");
    on_secrets(&mut app);
}

#[test]
fn settings_search_opens_the_secrets_page() {
    let mut app = start("/settings/general");
    app.wait_for("role:button[Secrets]")
        .expect("the capability arrived");
    app.type_text("role:combobox[Search settings]", "secret providers")
        .expect("search");
    app.press("role:option[/^Secret providers/]")
        .expect("pick the result");
    on_secrets(&mut app);
}

#[test]
fn the_command_palette_opens_the_secrets_page() {
    let mut app = start("/settings/general");
    app.wait_for("role:button[Secrets]")
        .expect("the capability arrived");
    app.press_key("mod+k").expect("open command palette");
    app.type_text("role:combobox[Command palette]", "secret providers")
        .expect("filter the commands");
    app.press("role:option[/^Secret providers/]")
        .expect("pick the setting");
    on_secrets(&mut app);
}

#[test]
fn launching_at_the_secrets_address_stays_there() {
    let mut app = start("/settings/secrets");
    on_secrets(&mut app);
}
