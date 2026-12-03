//! EnvironmentMachineIcon and ProjectEnvironmentBadge from apps/web.

use nsh_core::{element::ImageSrc, prelude::*};
use t3_client::view_logic::shell::sidebar::chrome::{ProjectEnvironmentBadge, machine_label};
use t3_contracts::environment::EnvironmentMachineKind;

use crate::{
    i18n::{Value, t, tr},
    theme::tw,
    ui::{
        icon::Icon,
        tooltip::{TooltipOptions, tooltip, tooltip_create_handle},
    },
};

pub(super) fn icon(kind: EnvironmentMachineKind, classes: &str) -> impl IntoElement {
    let label = t(machine_label(kind.clone()));
    let asset = match kind {
        EnvironmentMachineKind::Server => Icon::Server.asset(),
        EnvironmentMachineKind::Cloud => Icon::Cloud.asset(),
        EnvironmentMachineKind::Desktop => Icon::Monitor.asset(),
        EnvironmentMachineKind::Laptop => Icon::Laptop.asset(),
        EnvironmentMachineKind::Linux => ImageSrc::svg_markup(include_str!("linux.svg")),
        EnvironmentMachineKind::MacMini => ImageSrc::svg_markup(MINI),
        EnvironmentMachineKind::MacStudio => ImageSrc::svg_markup(STUDIO),
    };
    svg(asset)
        .role(AccessibilityRole::Image)
        .label(label)
        .app_class(tw(classes))
}

pub(super) fn badge(badge: ProjectEnvironmentBadge) -> impl IntoElement {
    let label = tr(
        if badge.also_here {
            "Also on {machines}"
        } else {
            "On {machines}"
        },
        &[("machines", Value::Text(badge.labels))],
    );
    let details = tooltip_create_handle();
    view()
        .app_class(tw(
            "inline-flex shrink-0 items-center text-muted-foreground",
        ))
        .role(AccessibilityRole::Image)
        .label(label.clone())
        .child(
            view()
                .accessible(false)
                .child(icon(badge.machine, "size-3.5")),
        )
        .tooltip(tooltip(details, TooltipOptions::default(), text(label)))
}

const MINI: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75"><rect width="18" height="12" x="3" y="6" rx="2.5"/><circle cx="7.5" cy="12" r="1" fill="currentColor" stroke="none"/></svg>"#;
const STUDIO: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round"><rect width="18" height="14" x="3" y="5" rx="2"/><path d="M7 15h.01M11 15h.01M15 15h.01"/></svg>"#;
