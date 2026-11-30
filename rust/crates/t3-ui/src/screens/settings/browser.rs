//! Browser settings for the selected environment and this device's preview defaults.
use std::rc::Rc;

use futures::{StreamExt, future::LocalBoxFuture, stream::LocalBoxStream};
use nsh_core::prelude::*;
use t3_client::{
    ClientError,
    composition::ClientRuntime,
    platform::Platform,
    preview::settings::{
        BrowserCompatibility, BrowserPreference, default_profile, profile_catalog,
        valid_custom_search_url,
    },
    types::EnvironmentId,
};
use t3_contracts::{
    browser_profile::DEFAULT_BROWSER_PROFILE_ID,
    settings::{BrowserLinkTarget, BrowserSearchEngine},
};

use super::shell::{
    SettingsContext, SettingsRowProps, region, settings_page_container, settings_row,
    settings_section, settings_select, use_settings,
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

type Compatibility = dyn Fn(&EnvironmentId) -> BrowserCompatibility;
type Discovery = dyn Fn(&EnvironmentId) -> LocalBoxStream<'static, Result<usize, ClientError>>;
type Save =
    dyn Fn(&EnvironmentId, BrowserPreference) -> LocalBoxFuture<'static, Result<(), ClientError>>;

#[derive(Clone)]
pub(super) struct Services {
    compatibility: Rc<Compatibility>,
    discovery: Rc<Discovery>,
    save: Rc<Save>,
}

impl Services {
    pub(super) fn new<P: Platform + Clone + 'static>(client: &ClientRuntime<P>) -> Self {
        let settings = client.browser_settings();
        let compatibility = settings.clone();
        let discovery = settings.clone();
        Self {
            compatibility: Rc::new(move |environment| compatibility.compatibility(environment)),
            discovery: Rc::new(move |environment| discovery.discovery(environment)),
            save: Rc::new(move |environment, preference| settings.save(environment, preference)),
        }
    }
}

#[derive(Clone, PartialEq)]
struct Host {
    environment: EnvironmentId,
    compatibility: BrowserCompatibility,
}

#[derive(Clone, Copy)]
struct Page {
    context: SettingsContext,
    host: Memo<Option<Host>>,
    services: Stored<Option<Services>>,
    saving: Signal<bool>,
    save_error: Signal<Option<&'static str>>,
}

impl Page {
    fn can_save(self) -> bool {
        self.host.with(|host| {
            host.as_ref().is_some_and(|host| {
                matches!(host.compatibility, BrowserCompatibility::Available(_))
            })
        }) && !self.saving.get()
    }

    fn save(self, preference: BrowserPreference) {
        if !untracked(|| self.can_save()) {
            return;
        }
        let (Some(host), Some(services)) = (self.host.get_untracked(), self.services.get()) else {
            return;
        };
        let result = (services.save)(&host.environment, preference);
        self.saving.set(true);
        self.save_error.set(None);
        self.context.spawn(async move {
            let result = result.await;
            let _ = self.saving.try_set(false);
            let _ = self.save_error.try_set(match result {
                Ok(()) => None,
                Err(ClientError::SessionChanged) => {
                    Some("Connection or selection changed. Review and try again.")
                }
                Err(_) => Some("The save failed. Try reconnecting and saving again."),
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
            compatibility,
        })
    });
    let page = Page {
        context,
        host,
        services,
        saving: signal(false),
        save_error: signal(None),
    };
    settings_page_container(
        view()
            .app_class(tw("flex flex-col gap-8"))
            .child(settings_section(
                "browser",
                Text::from("Browsing"),
                view()
                    .child(browser_status(page))
                    .child(link_target_choice(page))
                    .child(profile_choice(page))
                    .child(search_choice(page))
                    .child(region(
                        move || {
                            context.client_settings().browser_search_engine
                                == BrowserSearchEngine::Custom
                        },
                        move |custom| custom.then(|| custom_search(page)),
                    ))
                    .child(
                        text(move || {
                            if page.saving.get() {
                                t("Saving browser settings…")
                            } else {
                                page.save_error.get().map(t).unwrap_or_default()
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
            .description(|| Text::from("Choose where web links in chat open. Hold Control or Command to use the system browser."))
            .control(move || {
                let selected = computed(move || page.context.client_settings().browser_link_target.clone());
                settings_select(
                    "Open links in", "w-full sm:w-48",
                    vec![("system", Text::from("System browser")), ("app", Text::from("T3 Code"))],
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
        SettingsRowProps::titled("browser-profiles", Text::from("Default browser profile"))
            .description(|| {
                Text::from(
                    "New preview tabs use this profile. Profiles keep cookies and logins separate.",
                )
            })
            .control(move || {
                let catalog = computed(move || profile_catalog(&page.context.client_settings()));
                let selected = computed(move || {
                    default_profile(&page.context.client_settings(), &catalog.get())
                });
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
                        if let Some(next) =
                            next.filter(|id| id.as_ref() != selected.get_untracked())
                        {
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
                Text::from("The preview address bar uses this search engine for search terms.")
            })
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
    settings_row(SettingsRowProps::titled("browser-custom-search-url", Text::from("Custom search URL"))
        .description(|| Text::from("Use %s where the search terms go. Press Enter to save."))
        .status(move || (!saved.with(|url| valid_custom_search_url(url))).then(|| {
            Text::from("Enter an http or https URL containing %s. Searches use DuckDuckGo until then.")
        }))
        .control(move || {
            view().app_class(tw("w-full sm:w-64")).child(text_field(
                draft,
                t("https://example.com/search?q=%s"),
                t("Custom search URL"),
                InputSize::Default,
                move || {
                    let next = draft.with_untracked(|url| url.trim().to_owned());
                    if (next.is_empty() || valid_custom_search_url(&next)) && next != saved.get_untracked() {
                        page.save(BrowserPreference::CustomSearchUrl(next));
                    }
                },
            ).disabled(move || !page.can_save()))
        }))
}
