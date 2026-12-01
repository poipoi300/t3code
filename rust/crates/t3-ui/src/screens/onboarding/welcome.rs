//! The welcome route and the root's first-run overlay (WelcomePage.tsx and FirstRunGate.tsx).
use std::rc::Rc;

use futures::{StreamExt, lock::Mutex};
use nsh_core::prelude::*;
use t3_client::{
    ClientError,
    composition::{ClientRuntime, first_run::ImportSummary},
    platform::Platform,
    thread_views::composer::preferences::SettingsHydration,
    types::EnvironmentId,
    view_logic::onboarding::FirstRunDecision,
};

use super::{
    import::{self, ImportStep},
    providers,
};
use crate::{
    i18n::{Value, t, tr},
    runtime::{
        rt,
        services::links::external_link,
        tasks::{TaskOwner, watch},
    },
    state::{
        nav::{Route, navigator},
        url::{UrlRequest, UrlState},
    },
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        select::{SelectItem, SelectProps, Size, Value as SelectValue, select},
        toast::{SESSION_REFUSAL_NOTICE, ToastOptions, Variant, toast_manager},
    },
};

/// Binds the same two views to the host platform or to a paired test platform.
#[derive(Clone)]
pub struct Onboarding {
    page: Rc<dyn Fn() -> AnyElement>,
    gate: Rc<dyn Fn() -> AnyElement>,
}

impl Onboarding {
    pub fn new<P: Platform + Clone + 'static>(client: &ClientRuntime<P>) -> Self {
        let page = client.clone();
        let gate = client.clone();
        Self {
            page: Rc::new(move || welcome_page(page.clone())),
            gate: Rc::new(move || gate_view(gate.clone())),
        }
    }
    fn here() -> Option<Self> {
        use_context::<Self>().or_else(|| rt().backend().client().as_ref().map(Self::new))
    }
}

pub fn screen() -> AnyElement {
    Onboarding::here().map_or_else(crate::screens::home::screen, |service| (service.page)())
}

pub fn first_run_gate() -> AnyElement {
    Onboarding::here().map_or_else(|| view().into_element(), |service| (service.gate)())
}

fn gate_view<P: Platform + Clone + 'static>(client: ClientRuntime<P>) -> AnyElement {
    let service = client.first_run();
    let status = signal(service.snapshot());
    let nav = navigator();
    let mut changes = service.watch();
    watch(async move {
        while let Some(next) = changes.next().await {
            status.set(next);
        }
    });
    watch(async move { service.follow_completion().await });
    let urls = use_context::<UrlState>();
    effect(move || {
        let decision = status.with(|s| s.gate.decision);
        if urls.is_none() && decision == FirstRunDecision::Wizard && nav.top() == Route::Home {
            // This gate replaces the sole Home entry. Back at Welcome must stay put.
            nav.stack.set(vec![Route::Welcome]);
        }
    });
    let tasks = TaskOwner::here();
    dynamic(move || {
        let status = status.get();
        let route = nav.top();
        if status.catalog_ready && status.target.is_none() {
            return None;
        }
        let failed = matches!(status.hydration, SettingsHydration::Failed | SettingsHydration::Retrying);
        let pending = status.gate.decision == FirstRunDecision::Pending
            || (status.gate.decision == FirstRunDecision::Wizard && route == Route::Home);
        if !failed && !pending {
            return None;
        }
        Some(untracked(|| {
            let mut cover = view().test_id("first-run-gate").app_class(tw(
                "absolute inset-0 flex min-h-0 items-center justify-center bg-background px-6 text-foreground",
            ));
            if failed || status.gate.stalled {
                let client = client.clone();
                let retrying = status.hydration == SettingsHydration::Retrying;
                let (title, reason, action) = if failed {
                    ("Could not read settings", "Your saved settings could not be loaded.", "Retry")
                } else {
                    ("Still connecting", "T3 Code could not confirm this workspace.", "Reload")
                };
                let action = button(
                    ButtonContent::IconLabel {
                        icon: if retrying { crate::ui::icon::Icon::LoaderCircle } else { crate::ui::icon::Icon::RefreshCw },
                        label: t(action),
                    },
                    ButtonVariant::Outline,
                    ButtonSize::Sm,
                    move || retrying,
                    move || {
                        let client = client.clone();
                        let target = status.target.clone();
                        tasks.spawn(async move {
                            if failed {
                                client.composer_preferences().retry().await;
                            } else if let Some(target) = target {
                                let _ = client.reconnect(&target).await;
                            }
                        });
                    },
                );
                cover = cover.child(
                    view().app_class(tw("flex max-w-sm flex-col items-center text-center"))
                        .child(text(t(title)).role(AccessibilityRole::Header).app_class(tw("text-lg font-semibold")))
                        .child(text(t(reason)).app_class(tw("mt-2 text-sm text-muted-foreground")))
                        .child(view().app_class(tw("mt-5")).child(action)),
                );
            }
            cover.into_element()
        }))
    }).into_element()
}

fn welcome_page<P: Platform + Clone + 'static>(client: ClientRuntime<P>) -> AnyElement {
    let runtime = rt();
    let urls = use_context::<UrlState>();
    let selected = signal(None::<EnvironmentId>);
    let writer = TaskOwner::here();
    let writes = Rc::new(Mutex::new(()));
    let target = computed({
        let client = client.clone();
        move || {
            let environments = runtime.environments();
            let choice = selected.get();
            let resume = urls.and_then(|urls| {
                urls.location
                    .with(|loc| loc.hash.strip_prefix("#agents:").map(str::to_owned))
            });
            let first_run = client.first_run();
            let primary = first_run.target();
            let waiting = !first_run.catalog_ready()
                && (choice.is_some() || resume.is_some() || primary.is_none());
            let target = environments
                .iter()
                .find(|entry| Some(&entry.id) == choice.as_ref())
                .or_else(|| {
                    let resume = resume.as_deref()?;
                    environments
                        .iter()
                        .find(|entry| {
                            t3_client::view_logic::shell::navigation::encode_component(&entry.id.0)
                                == resume
                        })
                        .or_else(|| environments.iter().find(|entry| entry.id.0 == resume))
                })
                .map(|entry| entry.id.clone())
                .or(primary);
            (waiting, target)
        }
    });
    dynamic(move || {
        let target = target.get();
        untracked(|| match target {
            (true, _) => view().into_element(),
            (false, Some(id)) => page_for(client.clone(), id, selected, writer, writes.clone()),
            (false, None) => crate::screens::home::screen(),
        })
    })
    .into_element()
}

fn page_for<P: Platform + Clone + 'static>(
    client: ClientRuntime<P>,
    id: EnvironmentId,
    selected: Signal<Option<EnvironmentId>>,
    writer: TaskOwner,
    writes: Rc<Mutex<()>>,
) -> AnyElement {
    let runtime = rt();
    let label = computed({
        let id = id.clone();
        move || {
            runtime
                .environments()
                .iter()
                .find(|entry| entry.id == id)
                .map_or_else(|| t("this computer"), |entry| entry.label.clone())
        }
    });
    let config = computed({
        let id = id.clone();
        move || {
            runtime.store.track_environments();
            runtime
                .store
                .store()
                .snapshot()
                .environments
                .get(&id)
                .and_then(|state| state.config.clone())
                .map(crate::runtime::Shared)
        }
    });
    let ready = computed(move || {
        config.with(|config| providers::groups(config.as_deref()).ready_count > 0)
    });
    let busy = signal(false);
    let error = signal(None);
    let landing = signal(None::<Route>);
    let tasks = TaskOwner::here();
    let nav = navigator();
    let urls = use_context::<UrlState>();
    let step = ImportStep::mount(
        client.first_run().project_scans(id.clone()),
        id.clone(),
        busy,
        writer,
        writes,
    );
    let finish = {
        let first_run = client.first_run();
        let manager = toast_manager();
        move || {
            if busy.get_untracked() || step.get().waiting_for_picks() {
                return;
            }
            if let Some(id) = error.get_untracked() {
                manager.close(id);
            }
            let projects = step.get();
            let saved_landing = landing.get_untracked();
            let import = if saved_landing.is_none() && projects.scans.can_import() {
                match projects.prepare() {
                    Ok(import) => import,
                    Err(ClientError::SessionChanged) => {
                        error.set(Some(manager.add(ToastOptions {
                            variant: Variant::Info,
                            title: SESSION_REFUSAL_NOTICE.into(),
                            ..Default::default()
                        })));
                        projects.scans.refresh();
                        return;
                    }
                    Err(_) => return,
                }
            } else {
                None
            };
            busy.set(true);
            let first_run = first_run.clone();
            let manager = manager.clone();
            tasks.spawn(async move {
                let clear = projects.has_scan();
                let route = if let Some(route) = saved_landing {
                    route
                } else {
                    let mut summary = ImportSummary::default();
                    let mut lost = false;
                    if let Some(import) = import {
                        projects.save_picks().await;
                        match import.run(&mut summary).await {
                            Ok(()) => {}
                            Err(ClientError::DeliveryUnknown) => lost = true,
                            Err(cause) => {
                                let stale = matches!(cause, ClientError::SessionChanged);
                                error.set(Some(manager.add(ToastOptions {
                                    variant: if stale { Variant::Info } else { Variant::Error },
                                    title: if stale {
                                        SESSION_REFUSAL_NOTICE.into()
                                    } else {
                                        "Could not import projects".into()
                                    },
                                    ..Default::default()
                                })));
                                if stale {
                                    projects.scans.refresh();
                                }
                                busy.set(false);
                                return;
                            }
                        }
                    }
                    if let Some((warning, notice)) = import::import_notice(&summary, lost) {
                        manager.add(ToastOptions {
                            variant: if warning {
                                Variant::Warning
                            } else {
                                Variant::Success
                            },
                            title: crate::i18n::Text::content(notice),
                            timeout: if warning {
                                None
                            } else {
                                ToastOptions::default().timeout
                            },
                            ..Default::default()
                        });
                    }
                    let mut route = Route::Home;
                    if !lost
                        && let Some(project) = summary.landing
                        && let Ok(draft) = first_run.open_imported_project(project).await
                    {
                        route = Route::Draft(draft);
                    }
                    landing.set(Some(route.clone()));
                    route
                };
                if first_run.complete().await.is_ok() {
                    if clear {
                        projects.clear_selection().await;
                    }
                    busy.set(false);
                    if let Some(urls) = urls {
                        urls.request(UrlRequest::Replace(route.path()));
                    } else {
                        nav.open(route);
                    }
                } else {
                    error.set(Some(manager.add(ToastOptions {
                        variant: Variant::Error,
                        title: "Could not finish setup".into(),
                        description: Some("Your settings could not be saved. Try again.".into()),
                        ..Default::default()
                    })));
                    busy.set(false);
                }
            });
        }
    };
    let without = finish.clone();
    let machine = machine_selector(id.clone(), selected, busy);
    let refresh_scan = {
        let scans = step.get().scans.clone();
        Rc::new(move || scans.refresh())
    };
    let section = providers::section(client, id, config, label, refresh_scan);
    let main = view().app_class(tw("mx-auto flex min-h-full w-full max-w-3xl flex-col px-6 pt-12 pb-8 sm:pt-20"))
        .child(text(t("Welcome to T3 Code")).role(AccessibilityRole::Header).app_class(tw("text-2xl font-semibold tracking-tight text-foreground")))
        .child(text(move || SharedString::from(tr("Setting up {label}.",&[("label",Value::Text(label.get()))]))).app_class(tw("mt-1.5 text-sm text-muted-foreground")))
        .child(machine)
        .child(view().app_class(tw("mt-10 border-t border-border/60")).child(section).child(import::section(step)))
        .child(view().app_class(tw("mt-6 flex flex-row flex-wrap items-center justify-between gap-3"))
            .child(dynamic(move || (!ready.get()).then(|| untracked(|| button(ButtonContent::Label(t("Start without an agent")),ButtonVariant::GhostMuted,ButtonSize::Default,move || busy.get() || step.get().waiting_for_picks(),without.clone()).into_element()))))
            .child(view().app_class(tw("flex flex-row items-center gap-3")).child(dynamic(move || (!ready.get()).then(|| text(t("Set up one agent to start.")).app_class(tw("text-xs text-muted-foreground")))))
                .child(dynamic(move || {
                    let label = if busy.get() {
                        if landing.with(Option::is_none) && step.get().has_selection() { t("Importing…") } else { t("Starting…") }
                    } else if landing.with(Option::is_some) {
                        t("Finish setup")
                    } else {
                        step.get().label()
                    };
                    untracked(|| button(ButtonContent::Label(label), ButtonVariant::Default, ButtonSize::Default,
                        move || !ready.get() || busy.get() || step.get().waiting_for_picks(), finish.clone()).into_element())
                }))))
        .child(view().app_class(tw("mt-auto flex flex-row flex-wrap pt-12 text-2xs leading-relaxed text-muted-foreground/70"))
            .child(text(move || SharedString::from(config.with(|cfg| cfg.as_ref().and_then(|c| c.managed_policy.as_ref()).filter(|p| p.limits.as_ref().and_then(|l|l.telemetry)==Some(false)).map_or_else(||t("T3 Code collects anonymous usage data to improve the app. To opt out, see the"), |p| tr("{organization} turned off anonymous usage data. See the",&[("organization",Value::Text(p.organization.0.clone()))]))))))
            .child(external_link(||Some("https://t3.codes/privacy-policy".into()),|_|{}).child(text(t("privacy policy")).app_class(tw("underline decoration-current/40 underline-offset-2 hover:text-muted-foreground")))).child(text(t("."))));
    view()
        .app_class(tw("flex min-h-0 min-w-0 flex-1 flex-col bg-background"))
        .child(scroll().app_class(tw("min-h-0 flex-1")).child(main))
        .into_element()
}

fn machine_selector(
    id: EnvironmentId,
    selected: Signal<Option<EnvironmentId>>,
    busy: Signal<bool>,
) -> AnyElement {
    let runtime = rt();
    let urls = use_context::<UrlState>();
    let id = stored(id);
    dynamic(move || {
        let machines = runtime.environments();
        (machines.len() > 1).then(|| {
            untracked(|| {
                let current = id.get();
                let mut props = SelectProps::new("Machine");
                props.size = Size::Sm;
                props.value = SelectValue::Controlled(Some(current.0.into())).into();
                props.items = machines
                    .into_iter()
                    .map(|machine| SelectItem::new(machine.id.0, machine.label))
                    .collect::<Vec<_>>()
                    .into();
                props.disabled = busy.into();
                view()
                    .app_class(tw("mt-3 self-start"))
                    .child(select(props, move |value| {
                        let Some(value) = value else { return };
                        if busy.get_untracked() || value.as_ref() == id.get().0 {
                            return;
                        }
                        if let Some(urls) = urls {
                            let value =
                                t3_client::view_logic::shell::navigation::encode_component(&value);
                            urls.request(UrlRequest::Replace(format!("/welcome#agents:{value}")));
                        } else {
                            selected.set(Some(EnvironmentId(value.to_string())));
                        }
                    }))
                    .into_element()
            })
        })
    })
    .into_element()
}
