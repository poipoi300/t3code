use std::{cell::RefCell, rc::Rc};

use nsh_core::prelude::*;
use t3_client::preview::settings::profile_catalog;
use t3_contracts::browser_profile::{
    BROWSER_PROFILE_MAX_COUNT, BROWSER_PROFILE_NAME_MAX_LENGTH, BrowserProfile, BrowserProfileKind,
    DEFAULT_BROWSER_PROFILE_ID,
};

use super::{
    BrowserPreference, Page, ProfileDataAction, ProfileDataOperation, ProfileDataUnavailable,
    SettingsRowProps, default_profile, import_wizard::ImportMenu, region, settings_row,
};
use crate::{
    i18n::{Text, Value, t, tr},
    theme::{palette, tw},
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        dialog::{
            alert_dialog, alert_dialog_description, alert_dialog_footer, alert_dialog_header,
            alert_dialog_popup, alert_dialog_title,
        },
        icon::{Icon, icon},
        input::{InputSize, text_field},
        menu::{
            ItemOptions, MenuOptions, Variant, menu, menu_button, menu_item, menu_item_label,
            menu_popup,
        },
        toast::{ToastOptions, Variant as ToastVariant, report_interrupted_write, toast_manager},
    },
};

#[derive(Clone)]
struct Confirmation {
    name: String,
    operation: ProfileDataOperation,
    action: ProfileDataAction,
}

#[derive(Clone, Copy)]
struct Profiles {
    page: Page,
    pending: Stored<Option<Confirmation>>,
    dialog_open: Signal<bool>,
    busy: Signal<bool>,
    error: Signal<Option<Text>>,
}

impl Profiles {
    fn can_edit(self) -> bool {
        self.page.context.revision();
        self.page.can_save()
            && !self.busy.get()
            && self.page.services.with(|services| {
                services
                    .as_ref()
                    .is_some_and(|services| (services.hydrated)())
            })
    }

    fn clear_unavailable(self) -> Option<ProfileDataUnavailable> {
        self.page.context.revision();
        self.page.services.with(|services| {
            services
                .as_ref()
                .map_or(Some(ProfileDataUnavailable::NoBrowser), |services| {
                    (services.profile_data_availability)().err()
                })
        })
    }

    fn confirm(self, operation: ProfileDataOperation, profile: BrowserProfile) {
        let Some(services) = self.page.services.get() else {
            return;
        };
        match (services.bind_profile)(operation, profile.id) {
            Ok(action) => {
                self.pending.replace(Some(Confirmation {
                    name: profile.name,
                    operation,
                    action,
                }));
                self.error.set(None);
                self.dialog_open.set(true);
            }
            Err(error) => {
                if !report_interrupted_write(&error) {
                    crate::ui::toast::show_session_refusal();
                }
            }
        }
    }

    fn run(self) {
        if self.busy.get_untracked() {
            return;
        }
        let (Some(services), Some(confirmation)) = (self.page.services.get(), self.pending.get())
        else {
            return;
        };
        self.busy.set(true);
        self.error.set(None);
        let outcome = (services.run_profile)(confirmation.action);
        self.page.context.spawn(async move {
            let result = outcome.await;
            let _ = self.busy.try_set(false);
            match result {
                Ok(()) => {
                    let _ = self.dialog_open.try_set(false);
                    if confirmation.operation == ProfileDataOperation::Clear {
                        toast_manager().add(ToastOptions {
                            variant: ToastVariant::Success,
                            title: profile_message(
                                "Cleared {name}’s cookies and cache",
                                &confirmation.name,
                            ),
                            ..Default::default()
                        });
                    }
                }
                Err(error) => {
                    if report_interrupted_write(&error) {
                        let _ = self.dialog_open.try_set(false);
                    } else {
                        let message = match confirmation.operation {
                            ProfileDataOperation::Clear => {
                                profile_message("Could not clear {name}’s data", &confirmation.name)
                            }
                            ProfileDataOperation::Remove => {
                                Text::from("Profile data could not be deleted. Try again.")
                            }
                        };
                        let _ = self.error.try_set(Some(message));
                    }
                }
            }
        });
    }
}

pub(super) fn manage(page: Page) -> impl IntoElement {
    let controls = Profiles {
        page,
        pending: stored(None),
        dialog_open: signal(false),
        busy: signal(false),
        error: signal(None),
    };
    let full =
        move || page.context.client_settings().browser_profiles.len() >= BROWSER_PROFILE_MAX_COUNT;
    let import = ImportMenu::new(page);
    view().child(settings_row(
        SettingsRowProps::searchable("browser-profiles")
            .description(|| Text::from("Profiles separate cookies and logins. Incognito data is cleared when the app closes."))
            .status(move || full().then(|| Text::from("You’ve reached the profile limit")))
            .control(move || {
                menu_button(t("Add profile"), move || !controls.can_edit() || import.busy(),
                    text(t("Add profile")).app_class(tw("rounded-md border border-border px-3 py-1.5 text-sm")),
                    MenuOptions { align: Align::End, open: Some(import.menu_open), ..Default::default() },
                    menu_popup(view()
                        .child(menu_item(t("Blank profile"), ItemOptions { disabled: Prop::bind(full), ..Default::default() },
                            menu_item_label(t("Blank profile")),
                            move || page.save(BrowserPreference::CreateProfile { name: t("New profile") })))
                        .child(import.rows())),
                )
            })
            .children(move || {
                let default = computed(move || {
                    let settings = page.context.client_settings();
                    default_profile(&settings, &profile_catalog(&settings))
                });
                region(
                    move || profile_catalog(&page.context.client_settings()).into_iter().map(|profile| profile.id).collect::<Vec<_>>(),
                    move |custom| {
                        view().app_class(tw("my-2 rounded-lg border border-border/60"))
                            .children(std::iter::once(DEFAULT_BROWSER_PROFILE_ID.to_owned()).chain(custom)
                                .map(|id| row(controls, id, default))
                                .collect::<Vec<_>>())
                    },
                )
            }),
    )).child(region(
        move || controls.dialog_open.get(),
        move |open| open.then(|| confirmation_dialog(controls)),
    )).child(import.wizard())
}

fn unavailable_message(reason: ProfileDataUnavailable) -> String {
    match reason {
        ProfileDataUnavailable::NoBrowser => {
            t("Connect to an environment with a server browser to clear profile data.")
        }
        ProfileDataUnavailable::Offline(name) => tr(
            "Connect to {name}, or switch it off in Connections to clear profile data.",
            &[("name", Value::Text(name))],
        ),
        ProfileDataUnavailable::Restricted(name) => tr(
            "Permission to clear profile data is required on {name}.",
            &[("name", Value::Text(name))],
        ),
    }
}

fn profile_message(template: &'static str, name: &str) -> Text {
    Text::content(tr(template, &[("name", Value::Text(name.to_owned()))]))
}

fn row(controls: Profiles, profile_id: String, default: Memo<String>) -> AnyElement {
    let page = controls.page;
    let built_in = profile_id == DEFAULT_BROWSER_PROFILE_ID;
    let id = stored(profile_id);
    let current = move || id.with(|id| default.with(|selected| id == selected));
    let menu_open = signal(false);
    let profile = computed(move || {
        if built_in {
            return Some(BrowserProfile {
                id: DEFAULT_BROWSER_PROFILE_ID.into(),
                name: t("Default"),
                kind: BrowserProfileKind::Persistent,
            });
        }
        profile_catalog(&page.context.client_settings())
            .into_iter()
            .find(|profile| id.with(|id| id == &profile.id))
    });
    let saved = computed(move || {
        profile.with(|profile| {
            profile
                .as_ref()
                .map_or_else(String::new, |profile| profile.name.clone())
        })
    });
    let name = if built_in {
        text(t("Default")).app_class(tw("text-sm")).into_element()
    } else {
        rename_field(controls, id, saved, menu_open)
    };
    let action = |operation, label, variant| {
        menu_item(
            t(label),
            ItemOptions {
                disabled: Prop::bind(move || controls.clear_unavailable().is_some()),
                variant,
                ..Default::default()
            },
            menu_item_label(t(label)),
            move || {
                if let Some(profile) = profile.get_untracked() {
                    controls.confirm(operation, profile);
                }
            },
        )
        .into_element()
    };
    let options = menu(
        nsh_base::button()
            .accessibility_label(move || {
                Some(saved.with(|name| profile_message("{name} options", name).resolve()))
            })
            .disabled(move || !controls.can_edit())
            .child(
                view()
                    .app_class(tw("rounded-md p-1.5 hover:bg-muted"))
                    .child(icon(Icon::EllipsisVertical, 16.0, || palette().foreground)),
            ),
        MenuOptions {
            open: Some(menu_open),
            align: Align::End,
            ..Default::default()
        },
        menu_popup(
            view()
                .child(menu_item(
                    t("Set as default"),
                    ItemOptions {
                        disabled: Prop::bind(current),
                        ..Default::default()
                    },
                    menu_item_label(t("Set as default")),
                    move || page.save(BrowserPreference::Profile(id.get())),
                ))
                .child(action(
                    ProfileDataOperation::Clear,
                    "Clear cookies and cache",
                    Variant::Default,
                ))
                .child((!built_in).then(|| {
                    action(
                        ProfileDataOperation::Remove,
                        "Remove profile and data",
                        Variant::Destructive,
                    )
                }))
                .child(region(
                    move || controls.clear_unavailable(),
                    move |reason| {
                        reason.map(|reason| {
                            let label = unavailable_message(reason);
                            menu_item(
                                label.clone(),
                                ItemOptions {
                                    disabled: true.into(),
                                    ..Default::default()
                                },
                                menu_item_label(label),
                                || {},
                            )
                        })
                    },
                )),
        ),
    );
    view()
        .app_class(tw(
            "flex items-center gap-3 border-b border-border/60 px-3 py-2 last:border-b-0",
        ))
        .child(
            view()
                .app_class(tw("flex min-w-0 flex-1 items-center gap-2"))
                .child(name)
                .child(region(current, |is_default| {
                    is_default.then(|| {
                        text(t("Default"))
                            .app_class(tw("rounded-md border border-border px-1.5 py-0.5 text-xs"))
                    })
                })),
        )
        .child(options)
        .into_element()
}

fn rename_field(
    controls: Profiles,
    id: Stored<String>,
    saved: Memo<String>,
    menu_open: Signal<bool>,
) -> AnyElement {
    let page = controls.page;
    let draft = signal(saved.get_untracked());
    let pending = Rc::new(RefCell::new(None));
    effect(move || draft.set(saved.get()));
    effect({
        let pending = pending.clone();
        move || {
            let name = draft.with(|name| name.trim().to_owned());
            *pending.borrow_mut() = (!name.is_empty()
                && saved.with_untracked(|original| *original != name))
            .then_some(name);
        }
    });
    if let Some(services) = page.services.get() {
        let pending = pending.clone();
        let environment = page.host.get_untracked().map(|host| host.environment);
        let profile_id = id.get();
        cleanup(move || {
            if let Some(name) = pending.borrow_mut().take() {
                drop((services.save)(
                    environment.as_ref(),
                    BrowserPreference::RenameProfile {
                        id: profile_id.clone(),
                        name,
                    },
                    None,
                ));
            }
        });
    }
    let commit = {
        let pending = stored(pending);
        move || {
            if untracked(|| controls.can_edit()) {
                let next = pending.with(|pending| pending.borrow_mut().take());
                if let Some(name) = next {
                    page.save(BrowserPreference::RenameProfile { id: id.get(), name });
                } else if draft.with_untracked(|draft| draft.trim().is_empty()) {
                    draft.set(saved.get_untracked());
                }
            }
        }
    };
    effect(move || {
        if menu_open.get() {
            untracked(commit);
        }
    });
    view()
        .app_class(tw("w-full max-w-56"))
        .child(
            text_field(
                draft,
                String::new(),
                String::new(),
                InputSize::Default,
                commit,
            )
            .label(move || saved.with(|name| profile_message("Rename {name}", name).resolve()))
            .on_blur(commit)
            .max_length(BROWSER_PROFILE_NAME_MAX_LENGTH as u32)
            .disabled(move || !controls.can_edit()),
        )
        .child(text(t("Press Enter to save.")).app_class(tw("text-xs text-muted-foreground")))
        .into_element()
}

fn confirmation_dialog(controls: Profiles) -> AnyElement {
    let Some(confirmation) = controls.pending.get() else {
        return view().into_element();
    };
    let operation = confirmation.operation;
    let title = stored(profile_message(
        match operation {
            ProfileDataOperation::Clear => "Clear “{name}”’s cookies and cache?",
            ProfileDataOperation::Remove => "Remove “{name}”?",
        },
        &confirmation.name,
    ));
    let busy = move || controls.busy.get();
    alert_dialog(controls.dialog_open, move |state| {
        state.on_open_change(move |open| {
            if !controls.busy.get_untracked() {
                controls.dialog_open.set(open);
            }
        });
        alert_dialog_popup(state, Default::default(), move || {
            let description = match operation {
                ProfileDataOperation::Clear => "You are signed out of its sites. Server browser tabs open in this profile close now.",
                ProfileDataOperation::Remove => "Its cookies and logins are deleted. Desktop tabs already open in this profile stay open until you close them; server browser tabs close now.",
            };
            let header = view()
                .child(alert_dialog_title(state, move || title.get()))
                .child(alert_dialog_description(state, move || Text::from(description)))
                .child(region(move || controls.error.get(), |error| error.map(|error| text(error.resolve()))))
                .child(region(move || controls.clear_unavailable().filter(|_| operation == ProfileDataOperation::Remove), |reason| {
                    reason.map(|reason| text(unavailable_message(reason)))
                }));
            let cancel = button(ButtonContent::Label(t("Cancel")), ButtonVariant::Outline, ButtonSize::Default, busy,
                move || controls.dialog_open.set(false));
            let confirm = region(busy, move |working| {
                let label = match (operation, working) {
                    (ProfileDataOperation::Remove, true) => t("Removing…"),
                    (ProfileDataOperation::Remove, false) => t("Remove profile"),
                    (ProfileDataOperation::Clear, _) => t("Clear data"),
                };
                view().test_id("profile-data-confirmation-action").child(button(
                    ButtonContent::Label(label), ButtonVariant::Destructive, ButtonSize::Default,
                    move || busy() || (operation == ProfileDataOperation::Remove && controls.clear_unavailable().is_some()),
                    move || controls.run(),
                ))
            });
            view().child(alert_dialog_header(state, header))
                .child(alert_dialog_footer(state, Default::default(), view().flex_row().gap(px(8.0)).child(cancel).child(confirm)))
        })
    }).into_element()
}
