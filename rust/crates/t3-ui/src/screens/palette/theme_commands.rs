use std::collections::BTreeSet;

use nsh_core::prelude::*;
use t3_client::view_logic::shell::palette::{Group, Item};
use t3_theme::palette::{Appearance, AppearanceMode, built_in_themes};

use crate::i18n::{Text, Value, t, tr};
use crate::theme::{Edit, ThemeState, mode_key};
use crate::ui::toast::{ToastId, ToastOptions, toast_manager};

const APPEARANCES: [(&str, &str); 3] = [("system", "System"), ("light", "Light"), ("dark", "Dark")];

pub(super) fn show_appearance_toast(last: Stored<Option<ToastId>>, mode: &str) {
    let Some((_, label)) = APPEARANCES.iter().find(|(key, _)| *key == mode) else {
        return;
    };
    let options = ToastOptions {
        title: Text::content(tr("Appearance: {mode}", &[("mode", Value::from(t(label)))])),
        timeout: Some(std::time::Duration::from_millis(1500)),
        ..Default::default()
    };
    let manager = toast_manager();
    if !last
        .try_with(|id| id.is_some_and(|id| manager.update(id, options.clone())))
        .unwrap_or(true)
    {
        last.replace(Some(manager.add(options)));
    }
}

pub(super) fn groups(state: ThemeState) -> (Group, Group) {
    let choice = state.choice.get();
    let half = if dark() {
        Appearance::Dark
    } else {
        Appearance::Light
    };
    let active = choice.owner(half);
    let mut stock = Item::action("theme:standard", "T3 Code");
    stock.description = choice
        .catalog()
        .get(active)
        .is_none()
        .then(|| "Current".into());
    let mut seen = BTreeSet::new();
    let themes = std::iter::once(stock)
        .chain(
            built_in_themes()
                .iter()
                .chain(choice.custom.iter())
                .chain(choice.environment.iter())
                .filter(|theme| seen.insert(theme.id.as_str()))
                .map(|theme| {
                    let mut item =
                        Item::action(format!("theme:palette:{}", theme.id), &theme.label);
                    item.description = if theme.id == active {
                        Some("Current".into())
                    } else if let [mode] = theme.modes().as_slice() {
                        Some(format!("For {} mode", mode.as_str()))
                    } else {
                        None
                    };
                    item
                }),
        )
        .map(|mut item| {
            item.search_terms
                .extend(["theme".into(), "appearance".into()]);
            item
        })
        .collect();
    let appearance = APPEARANCES
        .into_iter()
        .map(|(key, title)| {
            let mut item = Item::action(format!("appearance:{key}"), title);
            item.search_terms
                .extend(["appearance".into(), "mode".into()]);
            item.description = (mode_key(choice.mode) == key).then(|| "Current".into());
            item
        })
        .collect();
    (
        Group {
            value: "themes".into(),
            label: "Change theme".into(),
            items: themes,
        },
        Group {
            value: "appearance".into(),
            label: "Change appearance".into(),
            items: appearance,
        },
    )
}

pub(super) fn edit(state: ThemeState, value: &str) -> Option<Edit> {
    if let Some(mode) = value.strip_prefix("appearance:") {
        return AppearanceMode::parse(mode).map(|_| Edit::Mode(mode.into()));
    }
    if value == "theme:standard" {
        let mode = state.choice.with_untracked(|choice| mode_key(choice.mode));
        return Some(Edit::Whole(mode.into()));
    }
    let id = value.strip_prefix("theme:palette:")?;
    state.choice.with_untracked(|choice| {
        let definition = choice.catalog().get(id)?;
        Some(if let [mode] = definition.modes().as_slice() {
            Edit::Half(*mode, Some(id.into()))
        } else {
            Edit::Whole(id.into())
        })
    })
}
