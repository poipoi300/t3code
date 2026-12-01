//! About and build information for the shared client.

use nsh_core::prelude::*;

use super::shell::{
    SettingsRowProps, region, settings_page_container, settings_row, settings_section, use_settings,
};
use crate::{
    i18n::{Text, t},
    state::nav::SettingsPage,
    theme::tw,
    ui::button::{ButtonContent, ButtonSize, ButtonVariant, button},
};

pub fn screen() -> AnyElement {
    let context = use_settings();
    let version = crate::runtime::client::app_version();
    settings_page_container(
        view()
            .app_class(tw("flex flex-col gap-8"))
            .child(settings_section(
                "about",
                "App".into(),
                view()
                    .child(settings_row(
                        SettingsRowProps::searchable("app-version")
                            .description(|| "Current version of the application.".into())
                            .control(move || {
                                button(
                                    ButtonContent::Custom {
                                        label: format!("Copy version {version}"),
                                        child: text(version).into_element(),
                                    },
                                    ButtonVariant::Outline,
                                    ButtonSize::Sm,
                                    || false,
                                    move || set_clipboard(version.to_owned()),
                                )
                            }),
                    ))
                    .child(settings_row(
                        SettingsRowProps::titled("app-build", "Build".into())
                            .description(|| Text::content(env!("T3_BUILD_TARGET"))),
                    )),
            ))
            .child(use_context::<UpdateTrackPanel>().map(|panel| (panel.0)()))
            .child(settings_section(
                "legal",
                "Legal".into(),
                settings_row(
                    SettingsRowProps::searchable("open-source-licenses")
                        .description(|| {
                            "Notices for dependencies and assets used by T3 Code.".into()
                        })
                        .control(move || {
                            button(
                                ButtonContent::Label(t("View licenses")),
                                ButtonVariant::Outline,
                                ButtonSize::Sm,
                                || false,
                                move || {
                                    context.open_page(SettingsPage::Licenses, Default::default())
                                },
                            )
                        }),
                ),
            )),
    )
    .into_element()
}

#[derive(Clone)]
pub(super) struct UpdateTrackPanel(std::rc::Rc<dyn Fn() -> AnyElement>);

impl UpdateTrackPanel {
    pub(super) fn new<P: t3_client::platform::Platform + Clone + 'static>(
        client: &t3_client::composition::ClientRuntime<P>,
    ) -> Self {
        let client = client.clone();
        Self(std::rc::Rc::new(move || update_track_for(&client)))
    }
}

fn update_track_for<P: t3_client::platform::Platform + Clone + 'static>(
    client: &t3_client::composition::ClientRuntime<P>,
) -> AnyElement {
    let environments = crate::screens::server_update::live_environments(client);
    let client = client.clone();
    region(
        move || environments.get(),
        move |environments| {
            if environments.is_empty() {
                return None;
            }
            let client = client.clone();
            Some(settings_section(
                "updates",
                t("Updates").into(),
                settings_row(
                    SettingsRowProps::searchable("update-track")
                        .description(|| "Switch the release track for a managed server.".into())
                        .control(move || {
                            view()
                                .app_class(tw("flex min-w-0 flex-col gap-3"))
                                .children(environments.iter().map(|(id, label)| {
                                    track_control(&client, id.clone(), label.clone())
                                }))
                        }),
                ),
            ))
        },
    )
}

fn track_control<P: t3_client::platform::Platform + Clone + 'static>(
    client: &t3_client::composition::ClientRuntime<P>,
    id: t3_client::types::EnvironmentId,
    label: String,
) -> AnyElement {
    use crate::{
        i18n::{Value as Arg, tr},
        runtime::tasks::TaskOwner,
        screens::server_update::{progress, report_start_error, track_state},
        ui::select::{SelectItem, SelectProps, Size, Value, select},
    };
    use t3_client::{
        composition::server_updates::PreparedServerUpdate, services::updates::ServerUpdateState,
    };
    use t3_contracts::{
        environment::cli_release_channel, ipc::DesktopUpdateChannelSchema as Track,
    };

    let state = track_state(client, &id);
    let tasks = TaskOwner::here();
    let checking = signal(false);
    let review = stored(None::<PreparedServerUpdate>);
    let proposed = signal(None::<(String, String)>);
    let failure = signal(None::<String>);
    let client = client.clone();
    let checking_client = client.clone();
    let checking_id = id.clone();
    let service = client.server_updates();
    let reporting_id = id.clone();
    view()
        .app_class(tw("flex min-w-0 flex-col gap-2"))
        .child(region(move || state.get(), move |(target, update)| {
            if target.is_none() && update == ServerUpdateState::Idle {
                return None;
            }
            let busy = matches!(update, ServerUpdateState::Running { .. });
            let control = target.map(|target| {
                let current = match cli_release_channel(&target.version) {
                    "preview" => return text(t("This server runs a preview build.")).into_element(),
                    "nightly" => "nightly",
                    _ => "latest",
                };
                let mut props = SelectProps::new("Update track");
                props.items = vec![
                    SelectItem::new("latest", t("Stable")),
                    SelectItem::new("nightly", t("Nightly")).disabled(target.nightly_denial.is_some()),
                ].into();
                props.value = Value::Controlled(Some(current.into())).into();
                let reason = target.denial.or_else(|| (!target.lookup).then(|| {
                    t("This server does not support registry lookups. Update it before switching tracks.")
                }));
                let disabled = busy || !target.maintain || reason.is_some();
                props.disabled = Prop::bind(move || disabled || checking.get() || proposed.with(Option::is_some));
                props.size = Size::Sm;
                let client = checking_client.clone();
                let id = checking_id.clone();
                view()
                    .child(select(props, move |option| {
                        let Some(option) = option.filter(|value| value.as_str() != current) else {
                            return;
                        };
                        if disabled || checking.get_untracked() || proposed.with_untracked(Option::is_some) {
                            return;
                        }
                        let (track, label) = if option.as_str() == "nightly" {
                            (Track::Nightly, t("Nightly"))
                        } else {
                            (Track::Latest, t("Stable"))
                        };
                        let plan = client.prepare_server_track_switch(&id, track);
                        checking.set(true);
                        failure.set(None);
                        tasks.spawn(async move {
                            match plan.await {
                                Ok(plan) => {
                                    let version = plan.target_version().to_owned();
                                    review.replace(Some(plan));
                                    proposed.set(Some((label, version)));
                                }
                                Err(error) => failure.set(Some(error.to_string())),
                            }
                            checking.set(false);
                        });
                    }))
                    .child(reason.map(text))
                    .into_element()
            });
            Some(view()
                .app_class(tw("flex flex-col gap-2"))
                .child(text(label.clone()).app_class(tw("text-xs text-muted-foreground")))
                .child(control)
                .child(progress(service.clone(), id.clone(), update)))
        }))
        .child(region(move || checking.get(), |pending| pending.then(|| text(t("Checking releases…")))))
        .child(region(move || failure.get(), |value| value.map(text)))
        .child(region(move || proposed.get(), move |plan| {
            let (track, version) = plan?;
            let client = client.clone();
            let id = reporting_id.clone();
            let confirm = tr("Switch to {track}", &[("track", Arg::Text(track))]);
            Some(view()
                .app_class(tw("flex flex-col gap-2"))
                .child(text(tr("Install t3@{version} and restart the server?", &[("version", Arg::Text(version))])))
                .child(view()
                    .app_class(tw("flex flex-row gap-2"))
                    .child(button(ButtonContent::Label(t("Cancel")), ButtonVariant::Outline, ButtonSize::Sm, || false, move || {
                        review.replace(None);
                        proposed.set(None);
                    }))
                    .child(button(ButtonContent::Label(confirm), ButtonVariant::Default, ButtonSize::Sm, || false, move || {
                        let Some(plan) = review.replace(None) else { return; };
                        let result = client.start_server_update(plan);
                        let service = client.server_updates();
                        let id = id.clone();
                        proposed.set(None);
                        tasks.spawn(async move {
                            if let Err(error) = result.await
                                && !matches!(error, t3_client::ClientError::Cancelled)
                            {
                                report_start_error(&service, &id, &error);
                            }
                        });
                    }))))
        }))
        .into_element()
}
