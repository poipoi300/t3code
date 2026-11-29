//! About and build information for the shared client.

use nsh_core::prelude::*;

use super::shell::{
    SettingsRowProps, settings_page_container, settings_row, settings_section, use_settings,
};
use crate::{
    i18n::{Text, t},
    state::nav::SettingsPage,
    theme::tw,
    ui::button::{ButtonContent, ButtonSize, ButtonVariant, button},
};

pub fn screen() -> AnyElement {
    let context = use_settings();
    let version = option_env!("T3_APP_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"));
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
