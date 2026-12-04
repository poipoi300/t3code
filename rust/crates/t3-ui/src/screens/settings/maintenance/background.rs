use super::super::{setting_controls::choices, shell::settings_select};
use super::*;
use crate::ui::{
    dialog::{
        DialogState, FooterVariant, dialog, dialog_close, dialog_description, dialog_footer,
        dialog_header, dialog_panel, dialog_popup, dialog_title,
    },
    select::{SelectItem, SelectProps, Size as SelectSize, Value as Selection, select},
};
use t3_client::services::settings::{maintenance::BackgroundPolicy, service::SettingsWriteAccess};

const PROFILES: &[(&str, &str)] = &[
    ("balanced", "Balanced"),
    ("performance", "Performance"),
    ("battery-saver", "Battery saver"),
];
fn policy(c: SettingsContext) -> BackgroundPolicy {
    BackgroundPolicy::read(&c.server_settings())
}
pub(super) fn row(c: SettingsContext) -> AnyElement {
    let open = signal(false);
    let single = move || single_id(c).is_some();
    let writable = move || {
        matches!(c.write_access(), SettingsWriteAccess::Writable)
            && single()
            && c.view().is_some_and(|v| !v.scope.is_project_scope())
    };
    effect(move || {
        if !writable() {
            open.set(false);
        }
    });
    settings_row(
        SettingsRowProps::searchable("background-activity")
            .first()
            .server(&["backgroundActivity"])
            .description(move || {
                let p = policy(c);
                if p.advanced {
                    let name = PROFILES.iter().find(|v| v.0 == p.profile).map_or("Balanced", |v| v.1);
                    Text::content(crate::i18n::tr("Uses custom intervals. Shared policy: {profile}.", &[("profile", crate::i18n::Value::Text(t(name)))]))
                } else {
                    Text::from(match p.profile {
                        "performance" => "Allows scoped background probes while any subscribed client remains connected.",
                        "battery-saver" => "Also pauses background probes when the host or client is on battery.",
                        _ => "Pauses probes for idle clients, locked hosts, or low power mode.",
                    })
                }
            })
            .reset(reset(c, "backgroundActivity", "background activity"))
            .control(move || {
                let picker = region(single, move |single| {
                    let mut items: Vec<_> = PROFILES.iter().map(|(value, name)| SelectItem::new(*value, t(name))).collect();
                    items.push(SelectItem::new("advanced", t(if single { "Advanced" } else { "Advanced (one environment)" })).disabled(!single));

                    let mut props = SelectProps::new("Background activity profile");
                    props.items = items.into();
                    props.size = SelectSize::Sm;
                    props.placeholder = Text::from("Mixed").into();
                    props.value = Prop::bind(move || {
                        let p = policy(c);
                        Selection::Controlled((!c.mixed(&["backgroundActivity"])).then(|| SharedString::from(if p.advanced { "advanced" } else { p.profile })))
                    });

                    select(props, move |next| match next.as_deref() {
                        Some("advanced") if writable() => open.set(true),
                        Some(v) if PROFILES.iter().any(|(id, _)| *id == v) => c.update(json!({
                        "backgroundActivity":{
                        "schemaVersion":1,
                        "profile":v,
                        "overrides":{
                        }}})),
                        _ => {}
                    })
                });
                view()
                    .app_class(tw("flex flex-row items-center gap-2"))
                    .child(picker)
                    .child(region(move || policy(c).advanced && writable(), move |visible| visible.then(|| action("Configure advanced background activity", ButtonSize::Sm, || false, move || open.set(true)))))
                    .child(dialog(open, move |state| {
                        dialog_popup(state, Default::default(), move || {
                            let header = dialog_header(state, view().child(dialog_title(state, || Text::from("Background Activity"))).child(dialog_description(state, || Text::from("Tune the shared power policy and the background intervals that feed it."))));

                            let panel = dialog_panel(state, advanced(c, state));
                            let footer = dialog_footer(
                                state,
                                FooterVariant::Default,
                                view()
                                    .app_class(tw("flex flex-row gap-2"))
                                    .child(action(
                                        "Reset all",
                                        ButtonSize::Default,
                                        move || !writable(),
                                        move || {
                                            c.update(json!({
"backgroundActivity":t3_contracts::settings::ServerSettings::default().background_activity}))
                                        },
                                    ))
                                    .child(dialog_close(state, ButtonContent::Label(t("Done")), ButtonVariant::Default, ButtonSize::Default, || false)),
                            );

                            view().child(header).child(panel).child(footer)
                        })
                    }))
            }),
    )
    .into_element()
}
fn advanced(c: SettingsContext, dialog: DialogState) -> AnyElement {
    let mut panel = view()
        .app_class(tw("flex min-w-0 flex-col rounded-xl border bg-card text-card-foreground"))
        .child(settings_row(SettingsRowProps::titled("", Text::from("Shared policy")).description(|| Text::from("Controls whether background work may run after a subscribed interval fires.")).control(move || {
            settings_select(
                "Shared background policy",
                "w-full sm:w-40",
                choices(PROFILES),
                move || policy(c).profile.into(),
                || false,
                move |v| {
                    c.update(json!({
"backgroundActivity":{
"schemaVersion":1,
"profile":"custom",
"baseProfile":v,
"overrides":policy(c).overrides}}))
                },
            )
        })));

    for (key, title, label, input_label, desc, min, step) in [
        (
            "automaticGitFetchInterval",
            "Git fetch interval",
            "Git fetch interval",
            "Git fetch interval in seconds",
            "Refresh remote branch status in the background.",
            0,
            5,
        ),
        (
            "providerHealthRefreshInterval",
            "Provider health interval",
            "provider health interval",
            "Provider health interval in seconds",
            "Refresh provider availability, versions, and auth state. Model catalog updates follow Provider update checks.",
            0,
            30,
        ),
        (
            "hostPowerMonitorActiveInterval",
            "Host power monitor",
            "active host power interval",
            "Active host power interval in seconds",
            "Poll host power state while clients are active.",
            5,
            5,
        ),
        (
            "hostPowerMonitorIdleInterval",
            "Idle host monitor",
            "idle host power interval",
            "Idle host power interval in seconds",
            "Poll host power state when no foreground client is active.",
            5,
            30,
        ),
    ] {
        panel = panel.child(settings_row(
            SettingsRowProps::titled("", Text::from(title))
                .description(move || Text::from(desc))
                .control(move || {
                    interval(
                        c,
                        dialog,
                        key,
                        crate::ui::input::IntegerFieldProps {
                            label,
                            input_label,
                            min,
                            max: None,
                            step,
                        },
                    )
                }),
        ));
    }
    for (key, label) in [
        ("pauseWhenHostLocked", "Pause when host is locked"),
        ("pauseWhenHostLowPower", "Pause on host low power"),
        ("pauseWhenClientLowPower", "Pause on client low power"),
        ("pauseWhenOnBattery", "Pause on battery"),
    ] {
        panel = panel.child(settings_row(
            SettingsRowProps::titled("", Text::from(label)).control(move || {
                switch(
                    label,
                    ControlState {
                        checked: Prop::bind(move || policy(c).values[key] == true),
                        ..Default::default()
                    },
                    Size::Default,
                    move |on| write_override(c, key, json!(on), || {}),
                )
            }),
        ));
    }
    panel.into_element()
}
fn write_override(
    c: SettingsContext,
    key: &str,
    value: serde_json::Value,
    failed: impl Fn() + 'static,
) {
    let mut p = policy(c);
    p.values[key] = value;
    c.update_with(
        json!({
"backgroundActivity":{
"schemaVersion":1,
"profile":"custom",
"baseProfile":p.profile,
"overrides":p.values}}),
        failed,
    );
}
fn interval(
    c: SettingsContext,
    dialog: DialogState,
    key: &'static str,
    props: crate::ui::input::IntegerFieldProps,
) -> impl IntoElement {
    view()
        .app_class(tw("flex flex-row items-center gap-2"))
        .child(crate::ui::input::integer_field(
            props,
            move || (policy(c).values[key].as_f64().unwrap_or_default() / 1000.).round() as i64,
            move |seconds, failed| {
                write_override(c, key, json!(seconds.saturating_mul(1000)), failed);
            },
            move || dialog.close(),
        ))
        .child(text(t("seconds")).app_class(tw("text-xs text-muted-foreground")))
}
