//! The browser import wizard (`BrowserImportWizard.tsx`).
//!
//! Choosing a browser under "Import from" opens it. The Import button is the user's explicit
//! confirmation: nothing is read from the other browser before it, and the action it creates is
//! bound to the environment session and the choices shown. The host reads and writes the
//! cookies; this screen never holds one.
use std::rc::Rc;

use nsh_core::prelude::*;
use t3_client::{
    ClientError,
    preview::browser_import::{
        Check, WizardStep, WizardTargetProfile, WizardTargetSelection, can_close_wizard,
        failure_copy, format_skipped_domains, initial_target_selection, initial_wizard_step,
        is_retryable_reason, outcome_to_step, refreshed_source_profile_directory,
        refreshed_source_step, resolve_wizard_target,
    },
    types::EnvironmentId,
};
use t3_contracts::{
    browser_import::{
        BrowserImportFailureReason, BrowserImportSource, BrowserImportUnavailableReason,
    },
    browser_profile::{BROWSER_PROFILE_MAX_COUNT, DEFAULT_BROWSER_PROFILE_ID},
};

use super::{Page, Services, region};
use crate::{
    i18n::{Text, Value, t, tr},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        dialog::{
            MaxWidth, PopupOptions, dialog, dialog_description, dialog_footer, dialog_header,
            dialog_panel, dialog_popup, dialog_title,
        },
        menu::{
            ItemOptions, menu_group, menu_group_label, menu_item, menu_item_label, menu_separator,
        },
        skeleton::{SpinnerSize, Tone, spinner},
        toast::{SESSION_REFUSAL_NOTICE, report_interrupted_write},
    },
};

/// A browser chosen under "Import from", with the environment the cookies are for.
#[derive(Clone, PartialEq)]
pub(super) struct ImportSession {
    pub source: BrowserImportSource,
    pub environment: EnvironmentId,
    pub environment_name: String,
}

const NO_LONGER_AVAILABLE: &str =
    "That profile is no longer available. Choose where to import these cookies.";

fn named(template: &'static str, name: &str) -> String {
    tr(template, &[("name", Value::Text(name.to_owned()))])
}

fn cookie_count(count: i64) -> String {
    tr(
        "{count, plural, one {# cookie} other {# cookies}}",
        &[("count", Value::Int(count))],
    )
}

fn count_label(count: Option<i64>) -> Option<String> {
    match count? {
        0 => Some(t("no cookies")),
        count => Some(cookie_count(count)),
    }
}

#[derive(Clone, Copy)]
struct Wizard {
    page: Page,
    open: Signal<bool>,
    step: Signal<WizardStep>,
    source: Signal<BrowserImportSource>,
    source_directory: Signal<String>,
    target: Signal<WizardTargetSelection>,
    target_error: Signal<Option<String>>,
    environment: Stored<EnvironmentId>,
    environment_name: Stored<String>,
    new_profile_id: Stored<Option<String>>,
}

impl Wizard {
    fn services(self) -> Option<Services> {
        self.page.services.get()
    }

    fn target_profiles(self) -> Vec<WizardTargetProfile> {
        let settings = self.page.context.client_settings();
        std::iter::once(WizardTargetProfile {
            id: DEFAULT_BROWSER_PROFILE_ID.into(),
            name: t("Default"),
        })
        .chain(
            t3_client::preview::settings::profile_catalog(&settings)
                .into_iter()
                .map(|profile| WizardTargetProfile {
                    id: profile.id,
                    name: profile.name,
                }),
        )
        .collect()
    }

    fn can_create_profile(self) -> bool {
        let settings = self.page.context.client_settings();
        self.services()
            .is_some_and(|services| (services.hydrated)())
            && t3_client::preview::settings::profile_catalog(&settings).len()
                < BROWSER_PROFILE_MAX_COUNT
    }

    fn close(self) {
        if can_close_wizard(&self.step.get_untracked()) {
            self.open.set(false);
        }
    }

    /// Only the Import and Try again buttons call this, and it leaves their steps before it
    /// returns: the engine commits between presses, so a second press finds no button
    /// (`a_second_press_before_the_wizard_moves_on_does_not_import_twice`). The web needs an
    /// in-flight ref because React applies the step change after the event.
    fn run_import(self) {
        let Some(services) = self.services() else {
            return;
        };
        let targets = self.target_profiles();
        let Some(profile_id) = self.new_profile_id.with(|id| id.clone()) else {
            return;
        };
        let Some(chosen) =
            resolve_wizard_target(&self.target.get_untracked(), &profile_id, &targets)
        else {
            self.target_error.set(Some(t(NO_LONGER_AVAILABLE)));
            self.step.set(WizardStep::Configure);
            return;
        };
        self.target_error.set(None);
        let source = self.source.get_untracked();
        let directory = self.source_directory.get_untracked();
        let environment = self.environment.get();
        // The action exists only now, from the choices on screen.
        let action = match (services.bind_import)(&environment, &source, &directory, chosen) {
            Ok(action) => action,
            Err(error) => {
                self.interrupted(&error);
                return;
            }
        };
        self.step.set(WizardStep::Importing);
        let outcome = (services.run_import)(action);
        self.page.context.spawn(async move {
            let result = outcome.await;
            match result {
                Ok(outcome) => {
                    let _ = self.step.try_set(outcome_to_step(outcome));
                }
                Err(error) => {
                    let _ = self.step.try_set(blocked_by(&error));
                    report_interrupted_write(&error);
                }
            }
        });
    }

    fn interrupted(self, error: &ClientError) {
        report_interrupted_write(error);
        self.step.set(blocked_by(error));
    }

    fn recheck(self, check: Check, next: fn(Option<&BrowserImportSource>) -> WizardStep) {
        let Some(services) = self.services() else {
            return;
        };
        self.step.set(WizardStep::Checking(check));
        let sources = (services.import_sources)();
        let id = self.source.get_untracked().id;
        self.page.context.spawn(async move {
            match sources.await {
                Ok(sources) => {
                    let refreshed = sources.into_iter().find(|source| source.id == id);
                    if let Some(refreshed) = &refreshed {
                        if let Some(current) = self.source_directory.try_get() {
                            let _ = self
                                .source_directory
                                .try_set(refreshed_source_profile_directory(&current, refreshed));
                        }
                        let _ = self.source.try_set(refreshed.clone());
                    }
                    let _ = self.step.try_set(next(refreshed.as_ref()));
                }
                Err(_) => {
                    let _ = self.step.try_set(WizardStep::Blocked {
                        reason: BrowserImportFailureReason::ReadFailed,
                        message: None,
                    });
                }
            }
        });
    }
}

/// A session refusal or a lost reply reads as TypeScript words it; the import is never retried.
fn blocked_by(error: &ClientError) -> WizardStep {
    let message = match error {
        ClientError::SessionChanged => t(SESSION_REFUSAL_NOTICE),
        ClientError::DeliveryUnknown => t(&ClientError::DeliveryUnknown.to_string()),
        _ => {
            return WizardStep::Blocked {
                reason: BrowserImportFailureReason::ReadFailed,
                message: None,
            };
        }
    };
    WizardStep::Blocked {
        reason: BrowserImportFailureReason::ReadFailed,
        message: Some(message),
    }
}

pub(super) fn wizard(page: Page, session: ImportSession, on_closed: Rc<dyn Fn()>) -> AnyElement {
    let Some(services) = page.services.get() else {
        return view().into_element();
    };
    let targets_for_initial = {
        let settings = page.context.client_settings();
        std::iter::once(WizardTargetProfile {
            id: DEFAULT_BROWSER_PROFILE_ID.into(),
            name: t("Default"),
        })
        .chain(
            t3_client::preview::settings::profile_catalog(&settings)
                .into_iter()
                .map(|profile| WizardTargetProfile {
                    id: profile.id,
                    name: profile.name,
                }),
        )
        .collect::<Vec<_>>()
    };
    let can_create = (services.hydrated)()
        && t3_client::preview::settings::profile_catalog(&page.context.client_settings()).len()
            < BROWSER_PROFILE_MAX_COUNT;
    let wizard = Wizard {
        page,
        open: signal(true),
        step: signal(initial_wizard_step(&session.source)),
        source_directory: signal(
            session
                .source
                .profiles
                .first()
                .map(|profile| profile.directory.0.clone())
                .unwrap_or_default(),
        ),
        source: signal(session.source),
        target: signal(initial_target_selection(can_create, &targets_for_initial)),
        target_error: signal(None),
        environment: stored(session.environment),
        environment_name: stored(session.environment_name),
        new_profile_id: stored((services.new_profile_id)().ok()),
    };
    effect(move || {
        if !wizard.open.get() {
            on_closed();
        }
    });
    dialog(wizard.open, move |state| {
        state.on_open_change(move |open| {
            if open || can_close_wizard(&wizard.step.get_untracked()) {
                wizard.open.set(open);
            }
        });
        dialog_popup(
            state,
            PopupOptions {
                max_width: MaxWidth::Lg,
                show_close_button: false,
                ..Default::default()
            },
            move || {
                region(
                    move || wizard.step.get(),
                    move |step| step_view(wizard, state, step),
                )
            },
        )
    })
    .into_element()
}

type State = crate::ui::dialog::DialogState;

fn header(
    state: State,
    heading: impl Fn() -> String + 'static,
    description: impl Fn() -> String + 'static,
) -> impl IntoElement {
    dialog_header(
        state,
        view()
            .child(dialog_title(state, move || Text::content(heading())))
            .child(dialog_description(state, move || {
                Text::content(description())
            })),
    )
}

fn cancel_button(wizard: Wizard, label: &'static str) -> impl IntoElement {
    button(
        ButtonContent::Label(t(label)),
        ButtonVariant::Outline,
        ButtonSize::Default,
        || false,
        move || wizard.close(),
    )
}

fn primary_button(
    label: &'static str,
    disabled: impl Fn() -> bool + 'static,
    on_press: impl Fn() + 'static,
) -> impl IntoElement {
    button(
        ButtonContent::Label(t(label)),
        ButtonVariant::Default,
        ButtonSize::Default,
        disabled,
        on_press,
    )
}

fn footer(state: State, children: impl IntoElement) -> impl IntoElement {
    dialog_footer(state, Default::default(), children)
}

fn step_view(wizard: Wizard, state: State, step: WizardStep) -> AnyElement {
    let name = wizard.source.get_untracked().name.0;
    match step {
        WizardStep::Quit => {
            let heading = name.clone();
            view()
                .child(header(
                    state,
                    move || named("Quit {name} to import", &heading),
                    move || {
                        named(
                            "{name} is open, so its cookies can’t be read yet. Quit it, then continue.",
                            &name,
                        )
                    },
                ))
                .child(footer(
                    state,
                    view()
                        .flex_row()
                        .gap(px(8.0))
                        .child(cancel_button(wizard, "Cancel"))
                        .child(primary_button("I’ve quit it", || false, move || {
                            wizard.recheck(Check::Browser, refreshed_source_step);
                        })),
                ))
                .into_element()
        }
        WizardStep::FullDiskAccess { .. } => {
            // Only macOS asks for it, and macOS import comes with the Apple pass.
            view()
                .child(header(
                    state,
                    move || named("Couldn’t import from {name}", &name),
                    || {
                        t(failure_copy(
                            BrowserImportFailureReason::NeedsFullDiskAccess,
                        ))
                    },
                ))
                .child(footer(state, cancel_button(wizard, "Close")))
                .into_element()
        }
        WizardStep::Configure => configure(wizard, state),
        WizardStep::Importing => view()
            .child(header(
                state,
                || t("Importing cookies"),
                || t("This may take a moment."),
            ))
            .child(dialog_panel(
                state,
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(12.0))
                    .child(spinner(SpinnerSize::Md, Tone::Muted))
                    .child(text(t("Importing…")).app_class(tw("text-sm text-muted-foreground"))),
            ))
            .into_element(),
        WizardStep::Checking(check) => {
            let heading = name.clone();
            view()
                .child(header(
                    state,
                    move || named("Checking {name}", &heading),
                    move || match check {
                        Check::FullDiskAccess => t("Checking Full Disk Access."),
                        Check::Browser => t("Checking whether the browser has closed."),
                    },
                ))
                .child(dialog_panel(
                    state,
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(12.0))
                        .child(spinner(SpinnerSize::Md, Tone::Muted))
                        .child(
                            text(match check {
                                Check::FullDiskAccess => t("Checking access…"),
                                Check::Browser => t("Checking…"),
                            })
                            .app_class(tw("text-sm text-muted-foreground")),
                        ),
                ))
                .into_element()
        }
        WizardStep::Done {
            imported,
            skipped,
            skipped_domains,
            target_name,
        } => {
            let environment = wizard.environment_name.get();
            let heading = if imported > 0 {
                tr(
                    "Imported {count, plural, one {# cookie} other {# cookies}}",
                    &[("count", Value::Int(imported))],
                )
            } else if skipped > 0 {
                tr(
                    "Skipped {count, plural, one {# cookie} other {# cookies}}",
                    &[("count", Value::Int(skipped))],
                )
            } else {
                t("No cookies found")
            };
            let description = if imported > 0 {
                let base = tr(
                    "Added to {name} for {environment}.",
                    &[
                        ("name", Value::Text(target_name)),
                        ("environment", Value::Text(environment.clone())),
                    ],
                );
                if skipped > 0 {
                    format!(
                        "{base} {}",
                        tr(
                            "{count, plural, one {# cookie} other {# cookies}} skipped.",
                            &[("count", Value::Int(skipped))]
                        )
                    )
                } else {
                    base
                }
            } else if skipped > 0 {
                tr(
                    "No cookies were imported for {name}.",
                    &[("name", Value::Text(environment.clone()))],
                )
            } else {
                tr(
                    "There were no cookies to import for {name}.",
                    &[("name", Value::Text(environment))],
                )
            };
            view()
                .child(header(
                    state,
                    move || heading.clone(),
                    move || description.clone(),
                ))
                .child((!skipped_domains.is_empty()).then(|| {
                    dialog_panel(
                        state,
                        view()
                            .child(text(t("Skipped")).app_class(tw(
                                "text-xs font-medium uppercase tracking-wide text-muted-foreground",
                            )))
                            .child(
                                text(format_skipped_domains(&skipped_domains))
                                    .app_class(tw("mt-1 text-sm text-foreground")),
                            ),
                    )
                }))
                .child(footer(
                    state,
                    primary_button("Done", || false, move || wizard.close()),
                ))
                .into_element()
        }
        WizardStep::Blocked { reason, message } => {
            let retry = message.is_none() && is_retryable_reason(reason);
            let body = message.unwrap_or_else(|| t(failure_copy(reason)));
            view()
                .child(header(
                    state,
                    move || named("Couldn’t import from {name}", &name),
                    move || body.clone(),
                ))
                .child(footer(
                    state,
                    view()
                        .flex_row()
                        .gap(px(8.0))
                        .child(cancel_button(wizard, "Close"))
                        .child(retry.then(|| {
                            primary_button("Try again", || false, move || wizard.run_import())
                        })),
                ))
                .into_element()
        }
    }
}

fn tile(
    label: String,
    subtitle: Option<String>,
    selected: impl Fn() -> bool + 'static,
    on_select: impl Fn() + 'static,
) -> impl IntoElement {
    let selected = Rc::new(selected);
    let indicator = selected.clone();
    nsh_base::button()
        .accessibility_label(SharedString::from(label.clone()))
        .selected(move || selected())
        .on_press(on_select)
        .app_class(tw(
            "flex w-full cursor-pointer flex-row items-center justify-between gap-3 rounded-lg border border-border/60 px-3 py-2 text-left outline-none hover:bg-muted/40 focus-visible:ring-2 focus-visible:ring-ring",
        ))
        .child(
            view()
                .app_class(tw("min-w-0"))
                .child(text(label).app_class(tw("block truncate text-sm font-medium text-foreground")))
                .child(subtitle.map(|subtitle| {
                    text(subtitle).app_class(tw("block truncate text-xs tabular-nums text-muted-foreground"))
                })),
        )
        .child(text(move || if indicator() { "●" } else { "○" }).app_class(tw("text-xs text-muted-foreground")))
}

fn configure(wizard: Wizard, state: State) -> AnyElement {
    let source = wizard.source.get_untracked();
    let environment = wizard.environment_name.get();
    let heading = source.name.0.clone();
    let can_create = wizard.can_create_profile();
    let targets = wizard.target_profiles();
    let missing_target = {
        let targets = targets.clone();
        move || {
            matches!(wizard.target.get(), WizardTargetSelection::Existing { profile_id }
                if !targets.iter().any(|profile| profile.id == profile_id))
        }
    };
    let uncreatable =
        move || !can_create && matches!(wizard.target.get(), WizardTargetSelection::New);
    let feedback = {
        let missing = missing_target.clone();
        move || -> Option<String> {
            wizard.target_error.get().or_else(|| {
                if missing() {
                    Some(t(NO_LONGER_AVAILABLE))
                } else if uncreatable() {
                    Some(t(
                        "You've reached the profile limit. Choose an existing profile to import into.",
                    ))
                } else {
                    None
                }
            })
        }
    };
    let from = source.profiles.iter().fold(
        view()
            .app_class(tw("flex flex-1 flex-col gap-2"))
            .child(text(t("From")).app_class(tw(
                "text-xs font-medium uppercase tracking-wide text-muted-foreground",
            ))),
        |column, profile| {
            let directory = profile.directory.0.clone();
            let select = directory.clone();
            column.child(tile(
                profile.name.0.clone(),
                count_label(profile.cookie_count.flatten()),
                move || {
                    wizard
                        .source_directory
                        .with(|current| *current == directory)
                },
                move || wizard.source_directory.set(select.clone()),
            ))
        },
    );
    let mut into =
        view()
            .app_class(tw("flex flex-1 flex-col gap-2"))
            .child(text(t("Into")).app_class(tw(
                "text-xs font-medium uppercase tracking-wide text-muted-foreground",
            )));
    if can_create {
        into = into.child(tile(
            t("New profile"),
            Some(t("Created for these cookies")),
            move || matches!(wizard.target.get(), WizardTargetSelection::New),
            move || {
                wizard.target.set(WizardTargetSelection::New);
                wizard.target_error.set(None);
            },
        ));
    }
    for profile in targets {
        let id = profile.id.clone();
        let select = profile.id;
        into = into.child(tile(
            profile.name,
            Some(t("Existing profile")),
            move || matches!(wizard.target.get(), WizardTargetSelection::Existing { profile_id } if profile_id == id),
            move || {
                wizard.target.set(WizardTargetSelection::Existing { profile_id: select.clone() });
                wizard.target_error.set(None);
            },
        ));
    }
    view()
        .child(header(
            state,
            move || named("Import from {name}", &heading),
            move || named("Choose which cookies to import for {name}.", &environment),
        ))
        .child(dialog_panel(
            state,
            view()
                .child(view().flex_row().gap(px(16.0)).child(from).child(into))
                .child(region(feedback, |message| {
                    message.map(|message| {
                        text(message)
                            .role(AccessibilityRole::Alert)
                            .app_class(tw("mt-3 text-sm text-destructive"))
                    })
                })),
        ))
        .child(footer(
            state,
            view()
                .flex_row()
                .gap(px(8.0))
                .child(cancel_button(wizard, "Cancel"))
                .child(primary_button(
                    "Import",
                    move || {
                        wizard
                            .source_directory
                            .with(|directory| directory.is_empty())
                            || missing_target()
                            || uncreatable()
                    },
                    move || wizard.run_import(),
                )),
        ))
        .into_element()
}

/// The "Import from" part of the Add profile menu, and the wizard a chosen browser opens.
#[derive(Clone, Copy)]
pub(super) struct ImportMenu {
    page: Page,
    /// The Add profile menu's open state: opening it lists the browsers again.
    pub menu_open: Signal<bool>,
    /// `None` while the host is still looking.
    sources: Signal<Option<Vec<BrowserImportSource>>>,
    session: Signal<Option<ImportSession>>,
}

impl ImportMenu {
    pub fn new(page: Page) -> Self {
        let menu = Self {
            page,
            menu_open: signal(false),
            sources: signal(None),
            session: signal(None),
        };
        effect(move || {
            if menu.menu_open.get() {
                untracked(|| menu.load());
            }
        });
        menu
    }

    fn available(self) -> bool {
        self.page.services.with(|services| {
            services
                .as_ref()
                .is_some_and(|services| (services.can_import)())
        })
    }

    fn load(self) {
        let Some(services) = self.page.services.get().filter(|_| self.available()) else {
            return;
        };
        let listing = (services.import_sources)();
        self.page.context.spawn(async move {
            match listing.await {
                Ok(sources) => {
                    let _ = self.sources.try_set(Some(sources));
                }
                // Keep what was listed before; a first failure lists nothing.
                Err(_) => {
                    if let Some(None) = self.sources.try_get() {
                        let _ = self.sources.try_set(Some(Vec::new()));
                    }
                }
            }
        });
    }

    /// Whether an import is open, which keeps the profile controls from changing under it.
    pub fn busy(self) -> bool {
        self.session.with(Option::is_some)
    }

    /// The menu rows. Nothing on a host that cannot read other browsers.
    pub fn rows(self) -> impl IntoElement {
        region(
            move || {
                self.page.context.revision();
                let services = self.page.services.get();
                let available = self.available();
                let denial = services.as_ref().and_then(|services| {
                    let (environment, _) = (services.import_destination)()?;
                    (services.import_denial)(&environment)
                });
                let destination = services
                    .as_ref()
                    .and_then(|services| (services.import_destination)());
                let hydrated = services
                    .as_ref()
                    .is_some_and(|services| (services.hydrated)());
                (available, denial, self.sources.get(), destination, hydrated)
            },
            move |(available, denial, sources, destination, hydrated)| {
                available.then(|| {
                    let disabled = |label: String| {
                        menu_item(
                            label.clone(),
                            ItemOptions {
                                disabled: true.into(),
                                ..Default::default()
                            },
                            menu_item_label(label),
                            || {},
                        )
                        .into_element()
                    };
                    let rows: Vec<AnyElement> = if let Some(denial) = denial {
                        vec![disabled(denial)]
                    } else if let Some(sources) = sources {
                        let importable: Vec<BrowserImportSource> = sources
                            .into_iter()
                            .filter(|source| {
                                !matches!(
                                    source.unavailable.flatten(),
                                    Some(
                                        BrowserImportUnavailableReason::NotInstalled
                                            | BrowserImportUnavailableReason::UnsupportedPlatform
                                    )
                                )
                            })
                            .collect();
                        if importable.is_empty() {
                            vec![disabled(t("No supported browsers found"))]
                        } else {
                            let mut rows: Vec<AnyElement> = importable
                                .into_iter()
                                .map(|source| {
                                    let name = source.name.0.clone();
                                    let destination = destination.clone();
                                    menu_item(
                                        name.clone(),
                                        ItemOptions {
                                            disabled: (!hydrated || destination.is_none()).into(),
                                            ..Default::default()
                                        },
                                        menu_item_label(name),
                                        move || {
                                            let Some((environment, environment_name)) =
                                                destination.clone()
                                            else {
                                                return;
                                            };
                                            self.session.set(Some(ImportSession {
                                                source: source.clone(),
                                                environment,
                                                environment_name,
                                            }));
                                        },
                                    )
                                    .into_element()
                                })
                                .collect();
                            if destination.is_none() {
                                rows.push(disabled(t(
                                    "Connect to an environment to import cookies",
                                )));
                            }
                            rows
                        }
                    } else {
                        vec![disabled(t("Looking for browsers…"))]
                    };
                    view()
                        .child(menu_separator())
                        .child(menu_group(
                            t("Import from"),
                            view()
                                .child(menu_group_label(t("Import from"), false))
                                .children(rows),
                        ))
                        .into_element()
                })
            },
        )
    }

    /// The open wizard, if a browser was chosen.
    pub fn wizard(self) -> impl IntoElement {
        region(
            move || self.session.get().map(|session| session.source.id),
            move |chosen| {
                chosen.and_then(|_| {
                    let session = self.session.get_untracked()?;
                    Some(wizard(
                        self.page,
                        session,
                        Rc::new(move || {
                            let _ = self.session.try_set(None);
                        }),
                    ))
                })
            },
        )
    }
}
