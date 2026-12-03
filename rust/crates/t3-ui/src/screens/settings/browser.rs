//! Browser settings for the selected environment and this device's preview defaults.
use std::{cell::RefCell, rc::Rc};

use futures::{StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use nsh_core::prelude::*;
use t3_client::{
    ClientError,
    composition::ClientRuntime,
    platform::Platform,
    preview::{
        browser_import::{ImportOutcome, WizardTarget},
        settings::{
            BrowserCompatibility, BrowserPreference, CUSTOM_SEARCH_URL_MAX_LENGTH, ImportAction,
            ProfileDataAction, ProfileDataOperation, ProfileDataUnavailable, default_profile,
            profile_catalog, valid_custom_search_url,
        },
    },
    services::settings::service::{SettingsScopeView, SettingsUpdateOutcome},
    types::EnvironmentId,
};
use t3_contracts::{
    browser_import::BrowserImportSource,
    browser_profile::DEFAULT_BROWSER_PROFILE_ID,
    settings::{BrowserLinkTarget, BrowserSearchEngine},
};

use super::shell::{
    RowReset, SettingsContext, SettingsRowProps, advanced_settings_with_close, region,
    settings_page_container, settings_row, settings_section, settings_select, show_outcome,
    use_settings,
};
use crate::{
    i18n::{Text, t, tr},
    runtime::tasks::watch,
    theme::tw,
    ui::{
        input::{InputSize, text_field},
        select::{SelectItem, SelectProps, Size, Value, select},
    },
};

mod defaults;
mod import_wizard;
mod profiles;

type Compatibility = dyn Fn(&EnvironmentId) -> BrowserCompatibility;
type Discovery = dyn Fn(&EnvironmentId) -> LocalBoxStream<'static, Result<usize, ClientError>>;
type Save = dyn Fn(
    Option<&EnvironmentId>,
    BrowserPreference,
    Option<String>,
) -> LocalBoxFuture<'static, Result<(), ClientError>>;

type SetAgentAccess =
    dyn Fn(&SettingsScopeView, bool) -> LocalBoxFuture<'static, SettingsUpdateOutcome>;
type BindProfile = dyn Fn(ProfileDataOperation, String) -> Result<ProfileDataAction, ClientError>;
type RunProfile = dyn Fn(ProfileDataAction) -> LocalBoxFuture<'static, Result<(), ClientError>>;
type ImportSources =
    dyn Fn() -> LocalBoxFuture<'static, Result<Vec<BrowserImportSource>, ClientError>>;
type BindImport = dyn Fn(
    &EnvironmentId,
    &BrowserImportSource,
    &str,
    WizardTarget,
) -> Result<ImportAction, ClientError>;
type ImportDestination = dyn Fn() -> Option<(EnvironmentId, String)>;
type ImportDenial = dyn Fn(&EnvironmentId) -> Option<String>;
type RunImport =
    dyn Fn(ImportAction) -> LocalBoxFuture<'static, Result<ImportOutcome, ClientError>>;

#[derive(Clone)]
pub(super) struct Services {
    compatibility: Rc<Compatibility>,
    discovery: Rc<Discovery>,
    save: Rc<Save>,
    hydrated: Rc<dyn Fn() -> bool>,
    set_agent_access: Rc<SetAgentAccess>,
    profile_data_availability: Rc<dyn Fn() -> Result<(), ProfileDataUnavailable>>,
    bind_profile: Rc<BindProfile>,
    run_profile: Rc<RunProfile>,
    can_import: Rc<dyn Fn() -> bool>,
    import_destination: Rc<ImportDestination>,
    import_denial: Rc<ImportDenial>,
    import_sources: Rc<ImportSources>,
    bind_import: Rc<BindImport>,
    run_import: Rc<RunImport>,
    new_profile_id: Rc<dyn Fn() -> Result<String, ClientError>>,
}

impl Services {
    pub(super) fn new<P: Platform + Clone + 'static>(client: &ClientRuntime<P>) -> Self {
        let settings = client.browser_settings();
        let compatibility = settings.clone();
        let discovery = settings.clone();
        let preferences = client.composer_preferences();
        let scoped_settings = client.settings();
        let profile_data = settings.clone();
        let profile_binding = settings.clone();
        let profile_run = settings.clone();
        let import = [(); 7].map(|()| settings.clone());
        let [can_import, destination, denial, sources, bind, run, new_id] = import;
        Self {
            can_import: Rc::new(move || can_import.can_import()),
            import_destination: Rc::new(move || destination.import_destination()),
            import_denial: Rc::new(move |environment| denial.import_denial(environment)),
            import_sources: Rc::new(move || sources.import_sources()),
            bind_import: Rc::new(move |environment, source, directory, target| {
                bind.bind_import(environment, source, directory, target)
            }),
            run_import: Rc::new(move |action| run.run_import(action)),
            new_profile_id: Rc::new(move || new_id.new_import_profile_id()),
            set_agent_access: Rc::new(move |view, enabled| {
                scoped_settings.update_bound(
                    view,
                    [("enableAgentBrowserAccess".into(), enabled.into())]
                        .into_iter()
                        .collect(),
                )
            }),
            hydrated: Rc::new(move || {
                preferences.hydration()
                    == t3_client::thread_views::composer::preferences::SettingsHydration::Ready
            }),
            profile_data_availability: Rc::new(move || profile_data.profile_data_availability()),
            bind_profile: Rc::new(move |operation, id| {
                profile_binding.bind_profile_data(operation, id)
            }),
            run_profile: Rc::new(move |action| profile_run.run_profile_data(action)),
            compatibility: Rc::new(move |environment| compatibility.compatibility(environment)),
            discovery: Rc::new(move |environment| discovery.discovery(environment)),
            save: Rc::new(move |environment, preference, custom_search_url| {
                settings.save_with_custom_search_url(environment, preference, custom_search_url)
            }),
        }
    }
}

#[derive(Clone, PartialEq)]
struct Host {
    environment: EnvironmentId,
    label: String,
    compatibility: BrowserCompatibility,
}

#[derive(Clone, Copy)]
struct Page {
    context: SettingsContext,
    host: Memo<Option<Host>>,
    services: Stored<Option<Services>>,
    pending_search: Stored<Rc<RefCell<Option<String>>>>,
    saving: Signal<bool>,
    save_error: Signal<Option<Text>>,
}

impl Page {
    fn can_save(self) -> bool {
        self.services.with(|services| services.is_some()) && !self.saving.get()
    }

    fn set_agent_access(self, enabled: bool) {
        let (Some(services), Some(view)) = (self.services.get(), untracked(|| self.context.view()))
        else {
            return;
        };
        let result = (services.set_agent_access)(&view, enabled);
        self.context
            .spawn(async move { show_outcome(&result.await) });
    }

    fn save(self, preference: BrowserPreference) {
        if !untracked(|| self.can_save()) {
            return;
        }
        let Some(services) = self.services.get() else {
            return;
        };
        let host = self.host.get_untracked();
        // A picker can remove the field or be followed immediately by a close.
        // Save its draft with the selection so both changes share a storage write.
        let pending = self.pending_search.with(|draft| draft.borrow_mut().take());
        let custom_search_url = match preference {
            BrowserPreference::ResetSearch | BrowserPreference::CustomSearchUrl(_) => None,
            _ => pending,
        };
        let result = (services.save)(
            host.as_ref().map(|host| &host.environment),
            preference,
            custom_search_url,
        );
        self.saving.set(true);
        self.save_error.set(None);
        self.context.spawn(async move {
            let result = result.await;
            let _ = self.saving.try_set(false);
            let _ = self.save_error.try_set(match result {
                Ok(()) => None,
                Err(ClientError::SessionChanged) => {
                    Some(Text::client_key(crate::ui::toast::SESSION_REFUSAL_NOTICE))
                }
                Err(ClientError::DeliveryUnknown) => {
                    Some(Text::client_key(ClientError::DeliveryUnknown.to_string()))
                }
                Err(_) => Some(Text::from(
                    "The save failed. Try reconnecting and saving again.",
                )),
            });
        });
    }
}

pub fn screen() -> AnyElement {
    let context = use_settings();
    let services = stored(use_context::<Services>());
    let host = computed(move || {
        context.revision();
        let view = context.view()?;
        let selected = view.selected.representative.as_ref()?;
        let environment = selected.environment_id.clone();
        let compatibility = services.with(|services| {
            services
                .as_ref()
                .map_or(BrowserCompatibility::Disconnected, |services| {
                    (services.compatibility)(&environment)
                })
        });
        Some(Host {
            environment,
            label: selected.label.clone(),
            compatibility,
        })
    });
    let page = Page {
        context,
        host,
        services,
        pending_search: stored(Rc::default()),
        saving: signal(false),
        save_error: signal(None),
    };
    let (viewport, commit_viewport) = defaults::viewport(page);
    settings_page_container(
        view()
            .app_class(tw("flex flex-col gap-8"))
            .child(settings_section(
                "browser-agent-access",
                Text::from("Agent access"),
                defaults::agent_access(page),
            ))
            .child(settings_section(
                "browser",
                Text::from("Browsing"),
                view()
                    .child(browser_status(page))
                    .child(link_target_choice(page))
                    .child(profile_choice(page))
                    .child(profiles::manage(page))
                    .child(defaults::floating_preview(page))
                    .child(search_choice(page))
                    .child(region(
                        move || {
                            context.client_settings().browser_search_engine
                                == BrowserSearchEngine::Custom
                        },
                        move |custom| custom.then(|| custom_search(page)),
                    ))
                    .child(advanced_settings_with_close(
                        &[
                            "browser-default-viewport",
                            "browser-default-zoom",
                            "browser-default-appearance",
                        ],
                        view()
                            .child(viewport)
                            .child(defaults::zoom(page))
                            .child(defaults::appearance(page)),
                        commit_viewport,
                    ))
                    .child(
                        text(move || {
                            if page.saving.get() {
                                t("Saving browser settings…").into()
                            } else {
                                page.save_error
                                    .get()
                                    .map(|message| message.resolve())
                                    .unwrap_or_default()
                            }
                        })
                        .app_class(tw("text-muted-foreground text-sm")),
                    ),
            )),
    )
    .into_element()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiscoveryStatus {
    Unavailable,
    Looking,
    Found(usize),
}

fn browser_status(page: Page) -> AnyElement {
    region(
        move || page.host.get(),
        move |host| {
            let compatibility = host
                .as_ref()
                .map_or(BrowserCompatibility::Disconnected, |host| {
                    host.compatibility
                });
            let discovery = signal(DiscoveryStatus::Unavailable);
            if let Some(host) = host.filter(|host| host.compatibility.can_discover())
                && let Some(services) = page.services.get()
            {
                discovery.set(DiscoveryStatus::Looking);
                let mut results = (services.discovery)(&host.environment);
                watch(async move {
                    while let Some(result) = results.next().await {
                        discovery.set(
                            result.map_or(DiscoveryStatus::Unavailable, DiscoveryStatus::Found),
                        );
                    }
                    discovery.set(DiscoveryStatus::Unavailable);
                });
            }
            settings_row(SettingsRowProps::titled("browser-compatibility", Text::from("Browser compatibility"))
            .first()
            .description(move || Text::from(match compatibility {
                BrowserCompatibility::Disconnected => "Connect to an environment to check browser support.",
                BrowserCompatibility::Restricted => "This connection does not allow browser previews.",
                BrowserCompatibility::Unsupported => "This environment does not advertise a server browser.",
                BrowserCompatibility::Unavailable(_) => "Browser unavailable",
                BrowserCompatibility::Available(_) => "Server browser available",
            }))
            .status(move || Some(match discovery.get() {
                DiscoveryStatus::Unavailable => Text::from("Local server discovery unavailable"),
                DiscoveryStatus::Looking => Text::from("Looking for local servers…"),
                DiscoveryStatus::Found(0) => Text::from("No local servers discovered"),
                DiscoveryStatus::Found(count) => Text::content(tr(
                    "{count, plural, one {# local server discovered} other {# local servers discovered}}",
                    &[("count", crate::i18n::Value::Int(count as i64))],
                )),
            })))
        },
    )
}

fn link_target_choice(page: Page) -> impl IntoElement {
    settings_row(
        SettingsRowProps::searchable("browser-link-target")
            .description(|| Text::from("Where links in the chat open. Hold ⌘ or Ctrl while clicking a link to open it in your default browser either way."))
            .reset(RowReset::new(
                "link target",
                move || page.can_save() && page.context.client_settings().browser_link_target != BrowserLinkTarget::System,
                move || page.save(BrowserPreference::LinkTarget(BrowserLinkTarget::System)),
            ))
            .control(move || {
                let selected = computed(move || page.context.client_settings().browser_link_target.clone());
                settings_select(
                    "Open links in", "w-full sm:w-48",
                    vec![("system", Text::from("Your default browser")), ("app", Text::from("T3 Code"))],
                    move || match selected.get() {
                        BrowserLinkTarget::System => "system".into(),
                        BrowserLinkTarget::App => "app".into(),
                    },
                    move || !page.can_save(),
                    move |next| {
                        let target = match next.as_str() {
                            "system" => BrowserLinkTarget::System,
                            "app" => BrowserLinkTarget::App,
                            _ => return,
                        };
                        if target != selected.get_untracked() {
                            page.save(BrowserPreference::LinkTarget(target));
                        }
                    },
                )
            }),
    )
}

fn profile_choice(page: Page) -> impl IntoElement {
    settings_row(
        SettingsRowProps::searchable("browser-default-profile").control(move || {
            let catalog = computed(move || profile_catalog(&page.context.client_settings()));
            let selected =
                computed(move || default_profile(&page.context.client_settings(), &catalog.get()));
            let mut props = SelectProps::new("Default browser profile");
            props.items = Prop::bind(move || {
                std::iter::once(SelectItem::new(DEFAULT_BROWSER_PROFILE_ID, t("Default")))
                    .chain(
                        catalog
                            .get()
                            .into_iter()
                            .map(|profile| SelectItem::new(profile.id, profile.name)),
                    )
                    .collect()
            });
            props.value = Prop::bind(move || Value::Controlled(Some(selected.get().into())));
            props.disabled = Prop::bind(move || !page.can_save());
            props.size = Size::Sm;
            view()
                .app_class(tw("w-full sm:w-48"))
                .child(select(props, move |next| {
                    if let Some(next) = next.filter(|id| id.as_ref() != selected.get_untracked()) {
                        page.save(BrowserPreference::Profile(next.to_string()));
                    }
                }))
        }),
    )
}

const ENGINES: [(BrowserSearchEngine, &str, &str); 7] = [
    (BrowserSearchEngine::Duckduckgo, "duckduckgo", "DuckDuckGo"),
    (BrowserSearchEngine::Google, "google", "Google"),
    (BrowserSearchEngine::Bing, "bing", "Bing"),
    (BrowserSearchEngine::Brave, "brave", "Brave Search"),
    (BrowserSearchEngine::Kagi, "kagi", "Kagi"),
    (BrowserSearchEngine::Ecosia, "ecosia", "Ecosia"),
    (BrowserSearchEngine::Custom, "custom", "Custom"),
];

fn search_choice(page: Page) -> impl IntoElement {
    settings_row(
        SettingsRowProps::searchable("browser-search-engine")
            .description(|| {
                Text::from(
                    "What the address bar searches when you type something that isn't a URL.",
                )
            })
            .reset(RowReset::new(
                "search engine",
                move || {
                    let settings = page.context.client_settings();
                    page.can_save()
                        && (settings.browser_search_engine != BrowserSearchEngine::Duckduckgo
                            || !settings.browser_custom_search_url.is_empty())
                },
                move || page.save(BrowserPreference::ResetSearch),
            ))
            .control(move || {
                let selected =
                    computed(move || page.context.client_settings().browser_search_engine.clone());
                settings_select(
                    "Search engine",
                    "w-full sm:w-48",
                    ENGINES
                        .iter()
                        .map(|(_, id, label)| (*id, Text::from(*label)))
                        .collect(),
                    move || {
                        ENGINES
                            .iter()
                            .find(|(engine, _, _)| *engine == selected.get())
                            .map_or_else(String::new, |(_, id, _)| (*id).into())
                    },
                    move || !page.can_save(),
                    move |next| {
                        if let Some((engine, _, _)) = ENGINES.into_iter().find(|(engine, id, _)| {
                            next == *id && *engine != selected.get_untracked()
                        }) {
                            page.save(BrowserPreference::SearchEngine(engine));
                        }
                    },
                )
            }),
    )
}

fn custom_search(page: Page) -> impl IntoElement {
    let saved = computed(move || {
        page.context
            .client_settings()
            .browser_custom_search_url
            .clone()
    });
    let draft = signal(saved.get_untracked());
    effect(move || draft.set(saved.get()));
    let pending = page.pending_search.get();
    effect({
        let pending = pending.clone();
        move || {
            let next = draft.with(|url| url.trim().to_owned());
            *pending.borrow_mut() = (next != saved.get_untracked()).then_some(next);
        }
    });
    if let Some(services) = page.services.get() {
        // NSH disposes the field's signals before running cleanup. The runtime
        // owns the write, so it can finish after the settings page disappears.
        cleanup(move || {
            let next = pending.borrow_mut().take();
            if let Some(url) = next {
                drop((services.save)(
                    None,
                    BrowserPreference::CustomSearchUrl(url),
                    None,
                ));
            }
        });
    }
    settings_row(SettingsRowProps::titled("browser-custom-search-url", Text::from("Custom search URL"))
        .description(|| Text::content(format!("{} {}", t("Use %s where the search terms go."), t("Press Enter to save."))))
        .status(move || (!saved.with(|url| valid_custom_search_url(url))).then(|| {
            Text::from("Enter an http or https URL containing %s. Searches use DuckDuckGo until then.")
        }))
        .control(move || {
            let commit = move || {
                let next = draft.with_untracked(|url| url.trim().to_owned());
                if next != saved.get_untracked() {
                    page.save(BrowserPreference::CustomSearchUrl(next));
                }
            };
            view().app_class(tw("w-full sm:w-64")).child(
                text_field(
                    draft,
                    t("https://example.com/search?q=%s"),
                    t("Custom search URL"),
                    InputSize::Default,
                    commit,
                )
                .on_blur(commit)
                .max_length(CUSTOM_SEARCH_URL_MAX_LENGTH)
                .disabled(move || !page.can_save()),
            )
        }))
}
