use std::{cell::RefCell, rc::Rc};

use nsh_core::prelude::*;
use t3_contracts::{
    preview::{
        PREVIEW_VIEWPORT_MAX_AREA, PREVIEW_VIEWPORT_MAX_DIMENSION, PREVIEW_VIEWPORT_MIN_DIMENSION,
        PREVIEW_ZOOM_LEVELS, PreviewAppearancePreference as Appearance,
        PreviewViewportSetting as Viewport, StoredPreviewViewportPresetId as PresetId,
    },
    settings::{ClientSettingsSchema, ServerSettings},
    wire::JsNumber,
};

use super::{
    BrowserPreference, Page, RowReset, SettingsRowProps, region, settings_row, settings_select,
};
use crate::{
    i18n::{Text, t},
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        icon::Icon,
        input::{InputSize, text_field},
        select::{SelectItem, SelectProps, Size, Value, select},
        switch::{ControlState, Size as SwitchSize, switch},
    },
};

const ACCESS: &str = "enableAgentBrowserAccess";

pub(super) fn agent_access(page: Page) -> impl IntoElement {
    let context = page.context;
    let default = ServerSettings::default().enable_agent_browser_access;
    let value = move || context.server_settings().enable_agent_browser_access;
    let mixed = move || context.mixed(&[ACCESS]);
    settings_row(
        SettingsRowProps::searchable("agent-browser-access")
            .first()
            .server(&[ACCESS])
            .description(move || Text::from(
                if context.view().is_some_and(|view| view.scope.is_project_scope()) {
                    "Allow agents in this project to use the shared browser. Applies when the agent session next starts."
                } else {
                    "Allow agents to use the shared browser. Projects can override it."
                }
            ))
            .reset(RowReset::new(
                "default browser access",
                move || mixed() || value() != default,
                move || page.set_agent_access(default),
            ))
            .control(move || {
                switch("Agent browser access", ControlState {
                    checked: Prop::bind(move || !mixed() && value()),
                    mixed: Prop::bind(mixed),
                    ..Default::default()
                }, SwitchSize::Default, move |enabled| page.set_agent_access(enabled))
            }),
    )
}

pub(super) fn floating_preview(page: Page) -> impl IntoElement {
    let default = ClientSettingsSchema::default().browser_auto_show_floating_preview;
    let value = move || {
        page.context
            .client_settings()
            .browser_auto_show_floating_preview
    };
    settings_row(
        SettingsRowProps::searchable("browser-auto-show-floating-preview")
            .description(|| Text::from("Show the floating preview when an agent opens a browser or device unless the agent says otherwise."))
            .reset(RowReset::new(
                "auto-show floating preview",
                move || page.can_save() && value() != default,
                move || page.save(BrowserPreference::AutoShowFloatingPreview(default)),
            ))
            .control(move || {
                switch("Auto-show floating preview", ControlState {
                    checked: Prop::bind(value),
                    disabled: Prop::bind(move || !page.can_save()),
                    ..Default::default()
                }, SwitchSize::Default, move |enabled| page.save(BrowserPreference::AutoShowFloatingPreview(enabled)))
            }),
    )
}

pub(super) fn zoom(page: Page) -> impl IntoElement {
    let default = || ClientSettingsSchema::default().browser_default_zoom_factor;
    let value = move || {
        page.context
            .client_settings()
            .browser_default_zoom_factor
            .clone()
    };
    settings_row(
        SettingsRowProps::searchable("browser-default-zoom")
            .description(|| Text::from("Page zoom applied to new browser tabs."))
            .reset(RowReset::new(
                "default browser zoom",
                move || page.can_save() && value() != default(),
                move || page.save(BrowserPreference::Zoom(default())),
            ))
            .control(move || {
                let mut props = SelectProps::new("Default browser zoom");
                props.items = PREVIEW_ZOOM_LEVELS
                    .iter()
                    .map(|level| {
                        SelectItem::new(level.to_string(), format!("{:.0}%", level * 100.0))
                    })
                    .collect::<Vec<_>>()
                    .into();
                props.value =
                    Prop::bind(move || Value::Controlled(Some(value().to_string().into())));
                props.disabled = Prop::bind(move || !page.can_save());
                props.size = Size::Sm;
                view()
                    .app_class(tw("w-full sm:w-40"))
                    .child(select(props, move |next| {
                        if let Some(level) = next
                            .and_then(|next| {
                                PREVIEW_ZOOM_LEVELS
                                    .iter()
                                    .find(|level| level.to_string() == next.as_ref())
                            })
                            .and_then(|level| JsNumber::from_f64(*level))
                        {
                            page.save(BrowserPreference::Zoom(level));
                        }
                    }))
            }),
    )
}

const APPEARANCES: [(Appearance, &str, &str); 3] = [
    (Appearance::System, "system", "System"),
    (Appearance::Light, "light", "Light"),
    (Appearance::Dark, "dark", "Dark"),
];

pub(super) fn appearance(page: Page) -> impl IntoElement {
    let default = ClientSettingsSchema::default().browser_default_appearance;
    let value = move || page.context.client_settings().browser_default_appearance;
    settings_row(
        SettingsRowProps::searchable("browser-default-appearance")
            .description(|| {
                Text::from(
                    "The color scheme pages are told to prefer. System follows your OS setting.",
                )
            })
            .reset(RowReset::new(
                "default browser appearance",
                move || page.can_save() && value() != default,
                move || page.save(BrowserPreference::Appearance(default)),
            ))
            .control(move || {
                settings_select(
                    "Default browser appearance",
                    "w-full sm:w-40",
                    APPEARANCES
                        .iter()
                        .map(|(_, id, label)| (*id, Text::from(*label)))
                        .collect(),
                    move || {
                        APPEARANCES
                            .iter()
                            .find(|(appearance, _, _)| *appearance == value())
                            .map_or_else(String::new, |(_, id, _)| (*id).into())
                    },
                    move || !page.can_save(),
                    move |next| {
                        if let Some((appearance, _, _)) =
                            APPEARANCES.into_iter().find(|(_, id, _)| *id == next)
                        {
                            page.save(BrowserPreference::Appearance(appearance));
                        }
                    },
                )
            }),
    )
}

struct Preset {
    id: PresetId,
    token: &'static str,
    name: &'static str,
    width: i64,
    height: i64,
}

fn dimensions(viewport: &Viewport) -> (i64, i64) {
    match viewport {
        Viewport::Fill {} => (1280, 800),
        Viewport::Freeform { width, height } | Viewport::Preset { width, height, .. } => {
            (*width, *height)
        }
    }
}

fn select_value(viewport: &Viewport) -> &'static str {
    match viewport {
        Viewport::Fill {} => "fill",
        Viewport::Preset { preset_id, .. } => PRESETS
            .iter()
            .find(|preset| preset.id == *preset_id)
            .map_or("responsive", |preset| preset.token),
        Viewport::Freeform { .. } => "responsive",
    }
}

fn resized(viewport: &Viewport, width: &str, height: &str) -> Option<Viewport> {
    let parse = |value: &str| {
        let value: u64 = value.trim().parse().ok()?;
        (PREVIEW_VIEWPORT_MIN_DIMENSION..=PREVIEW_VIEWPORT_MAX_DIMENSION)
            .contains(&value)
            .then_some(value)
    };
    let (width, height) = (parse(width)?, parse(height)?);
    if width * height > PREVIEW_VIEWPORT_MAX_AREA {
        return None;
    }
    let (width, height) = (width as i64, height as i64);
    (dimensions(viewport) != (width, height)).then_some(Viewport::Freeform { width, height })
}

pub(super) fn viewport(page: Page) -> (impl IntoElement, impl Fn() + 'static) {
    let value = computed(move || {
        page.context
            .client_settings()
            .browser_default_viewport
            .clone()
    });
    let (width, height) = dimensions(&value.get_untracked());
    let width = signal(width.to_string());
    let height = signal(height.to_string());
    let draft = stored(Rc::new(RefCell::new(None)));
    effect(move || {
        let (w, h) = dimensions(&value.get());
        width.set(w.to_string());
        height.set(h.to_string());
    });
    effect(move || {
        let next = width.with(|w| height.with(|h| resized(&value.get_untracked(), w, h)));
        draft.with(|draft| *draft.borrow_mut() = next);
    });
    if let Some(services) = page.services.get() {
        let draft = draft.get();
        let environment = page.host.get_untracked().map(|host| host.environment);
        cleanup(move || {
            if let Some(viewport) = draft.borrow_mut().take() {
                drop((services.save)(
                    environment.as_ref(),
                    BrowserPreference::Viewport(viewport),
                    None,
                ));
            }
        });
    }
    let apply = move |next| {
        if !untracked(|| page.can_save()) {
            return;
        }
        draft.with(|draft| draft.borrow_mut().take());
        page.save(BrowserPreference::Viewport(next));
    };
    let commit = move || {
        let next = width
            .with_untracked(|w| height.with_untracked(|h| resized(&value.get_untracked(), w, h)));
        if let Some(next) = next {
            apply(next);
        } else {
            let (w, h) = dimensions(&value.get_untracked());
            width.set(w.to_string());
            height.set(h.to_string());
        }
    };
    let row = settings_row(
        SettingsRowProps::searchable("browser-default-viewport")
            .description(|| Text::from("Tab size for you and agents. Fill fits the panel; other sizes show the device toolbar."))
            .status(move || (!matches!(value.get(), Viewport::Fill {})).then(|| Text::from("Press Enter to save.")))
            .reset(RowReset::new(
                "default browser viewport",
                move || page.can_save() && !matches!(value.get(), Viewport::Fill {}),
                move || apply(Viewport::Fill {}),
            ))
            .control(move || {
                let mut props = SelectProps::new("Default browser viewport");
                props.items = Prop::new(vec![SelectItem::new("fill", t("Fill panel")), SelectItem::new("responsive", t("Responsive"))]
                    .into_iter().chain(PRESETS.iter().map(|preset| SelectItem::new(preset.token, Text::from(preset.name).resolve()).group(t("Standard")))).collect());
                props.value = Prop::bind(move || Value::Controlled(Some(select_value(&value.get()).into())));
                props.disabled = Prop::bind(move || !page.can_save());
                props.size = Size::Sm;
                props.render_item = Some(Rc::new(|entry| {
                    let detail = PRESETS.iter().find(|preset| preset.token == entry.value.as_ref())
                        .map(|preset| text(format!("{} × {}", preset.width, preset.height))
                            .app_class(tw("text-xs tabular-nums text-muted-foreground")));
                    view().app_class(tw("flex w-full items-center justify-between gap-5"))
                        .child(text(entry.title.clone())).child(detail).into_element()
                }));
                let picker = select(props, move |next| {
                    let Some(next) = next else { return; };
                    let next = match next.as_ref() {
                        "fill" => Viewport::Fill {},
                        "responsive" => {
                            let current = draft.with(|draft| draft.borrow().clone())
                                .unwrap_or_else(|| value.get_untracked());
                            let (width, height) = dimensions(&current);
                            Viewport::Freeform { width, height }
                        }
                        token => {
                            let Some(preset) = PRESETS.iter().find(|preset| preset.token == token) else { return; };
                            Viewport::Preset { width: preset.width, height: preset.height, preset_id: preset.id }
                        }
                    };
                    apply(next);
                });
                view().app_class(tw("flex flex-wrap justify-end gap-2"))
                    .child(view().app_class(tw("w-full sm:w-44")).child(picker))
                    .child(region(move || !matches!(value.get(), Viewport::Fill {}), move |sized| {
                        sized.then(|| {
                            let dimension = |draft, label| view().app_class(tw("w-20")).child(
                                text_field(draft, String::new(), t(label), InputSize::Default, commit)
                                    .on_blur(commit)
                                    .disabled(move || !page.can_save())
                            );
                            view().app_class(tw("flex items-center gap-1"))
                                .child(dimension(width, "Default viewport width"))
                                .child(text(t("×")))
                                .child(dimension(height, "Default viewport height"))
                                .child(region(move || {
                                    let (w, h) = dimensions(&value.get());
                                    h >= w
                                }, move |landscape| {
                                    let label = if landscape { t("Rotate to landscape") } else { t("Rotate to portrait") };
                                    button(ButtonContent::Icon { icon: Icon::RotateCw, label }, ButtonVariant::Ghost, ButtonSize::IconSm,
                                        move || !page.can_save(), move || {
                                            let current = draft.with(|draft| draft.borrow().clone())
                                                .unwrap_or_else(|| value.get_untracked());
                                            let (width, height) = dimensions(&current);
                                            let rotated = match current {
                                                Viewport::Preset { preset_id, .. } => Viewport::Preset { width: height, height: width, preset_id },
                                                _ => Viewport::Freeform { width: height, height: width },
                                            };
                                            apply(rotated);
                                        })
                                }))
                        })
                    }))
            }),
    );
    (row, commit)
}

const PRESETS: &[Preset] = &[
    Preset {
        id: PresetId::IphoneSe,
        token: "iphone-se",
        name: "iPhone SE",
        width: 375,
        height: 667,
    },
    Preset {
        id: PresetId::IphoneXr,
        token: "iphone-xr",
        name: "iPhone XR",
        width: 414,
        height: 896,
    },
    Preset {
        id: PresetId::Iphone12Pro,
        token: "iphone-12-pro",
        name: "iPhone 12 Pro",
        width: 390,
        height: 844,
    },
    Preset {
        id: PresetId::Iphone14ProMax,
        token: "iphone-14-pro-max",
        name: "iPhone 14 Pro Max",
        width: 430,
        height: 932,
    },
    Preset {
        id: PresetId::Pixel7,
        token: "pixel-7",
        name: "Pixel 7",
        width: 412,
        height: 915,
    },
    Preset {
        id: PresetId::SamsungGalaxyS8Plus,
        token: "samsung-galaxy-s8-plus",
        name: "Samsung Galaxy S8+",
        width: 360,
        height: 740,
    },
    Preset {
        id: PresetId::SamsungGalaxyS20Ultra,
        token: "samsung-galaxy-s20-ultra",
        name: "Samsung Galaxy S20 Ultra",
        width: 412,
        height: 915,
    },
    Preset {
        id: PresetId::IpadMini,
        token: "ipad-mini",
        name: "iPad Mini",
        width: 768,
        height: 1024,
    },
    Preset {
        id: PresetId::IpadAir,
        token: "ipad-air",
        name: "iPad Air",
        width: 820,
        height: 1180,
    },
    Preset {
        id: PresetId::IpadPro,
        token: "ipad-pro",
        name: "iPad Pro",
        width: 1024,
        height: 1366,
    },
    Preset {
        id: PresetId::SurfacePro7,
        token: "surface-pro-7",
        name: "Surface Pro 7",
        width: 912,
        height: 1368,
    },
    Preset {
        id: PresetId::SurfaceDuo,
        token: "surface-duo",
        name: "Surface Duo",
        width: 540,
        height: 720,
    },
    Preset {
        id: PresetId::GalaxyZFold5,
        token: "galaxy-z-fold-5",
        name: "Galaxy Z Fold 5",
        width: 344,
        height: 882,
    },
    Preset {
        id: PresetId::AsusZenbookFold,
        token: "asus-zenbook-fold",
        name: "Asus Zenbook Fold",
        width: 853,
        height: 1280,
    },
    Preset {
        id: PresetId::SamsungGalaxyA5171,
        token: "samsung-galaxy-a51-71",
        name: "Samsung Galaxy A51/71",
        width: 412,
        height: 914,
    },
    Preset {
        id: PresetId::NestHub,
        token: "nest-hub",
        name: "Nest Hub",
        width: 1024,
        height: 600,
    },
    Preset {
        id: PresetId::NestHubMax,
        token: "nest-hub-max",
        name: "Nest Hub Max",
        width: 1280,
        height: 800,
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewport_dimensions_accept_only_bounded_integer_sizes() {
        let viewport = Viewport::Preset {
            width: 375,
            height: 667,
            preset_id: PresetId::IphoneSe,
        };
        for (w, h) in [
            ("", "667"),
            ("239", "667"),
            ("3841", "240"),
            ("3840", "2161"),
            ("240.5", "667"),
            ("375", "667"),
        ] {
            assert_eq!(resized(&viewport, w, h), None, "{w} × {h}");
        }
        assert_eq!(
            resized(&viewport, "3840", "2160"),
            Some(Viewport::Freeform {
                width: 3840,
                height: 2160
            })
        );
    }
}
