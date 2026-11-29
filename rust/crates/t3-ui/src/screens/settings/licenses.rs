//! Open-source notices assembled from the locked dependency graph during the build.

use nsh_core::prelude::*;
use serde_json::Value;

use super::shell::{region, settings_page_container, settings_section};
use crate::{
    i18n::{Text, t},
    runtime::services::links::link_opener_here,
    theme::tw,
    ui::{
        button::{ButtonContent, ButtonSize, ButtonVariant, button},
        collapsible::{CollapsibleHandle, collapsible_trigger},
        input::{InputSize, text_field},
    },
};

const LICENSES: &str = include_str!(concat!(env!("OUT_DIR"), "/licenses.json"));
const PAGE_SIZE: usize = 40;

#[derive(Clone, PartialEq)]
struct Notice {
    name: String,
    version: String,
    license: String,
    notice: String,
    source: Option<String>,
}

fn notices() -> Vec<Notice> {
    serde_json::from_str::<Vec<Value>>(LICENSES)
        .expect("the build emits a license manifest")
        .into_iter()
        .map(|row| Notice {
            name: field_text(&row, "name"),
            version: field_text(&row, "version"),
            license: field_text(&row, "license"),
            notice: field_text(&row, "notice"),
            source: row["source"].as_str().map(str::to_owned),
        })
        .collect()
}

fn field_text(row: &Value, key: &str) -> String {
    row[key].as_str().unwrap_or_default().to_owned()
}

pub fn screen() -> AnyElement {
    let notices = stored(notices());
    let query = signal(String::new());
    let count = signal(PAGE_SIZE);
    let matching = computed(move || {
        let query = query.get().trim().to_lowercase();
        notices.with(|all| {
            all.iter()
                .enumerate()
                .filter(|(_, notice)| {
                    [&notice.name, &notice.version, &notice.license]
                        .iter()
                        .any(|field| field.to_lowercase().contains(&query))
                })
                .map(|(index, _)| index)
                .collect::<Vec<_>>()
        })
    });
    effect(move || {
        let _ = query.get();
        count.set(PAGE_SIZE);
    });
    settings_page_container(settings_section(
        "open-source-licenses",
        Text::from("Open-source licenses"),
        view()
            .app_class(tw("flex flex-col gap-2 p-3"))
            .child(text_field(
                query,
                String::new(),
                t("Search open-source licenses"),
                InputSize::Default,
                || {},
            ))
            .child(
                text(move || {
                    let found = matching.with(Vec::len);
                    let total = notices.with(|notices| notices.len());
                    if found == total {
                        format!("{total} notices")
                    } else {
                        format!("{found} of {total} notices")
                    }
                })
                .app_class(tw("text-xs text-muted-foreground")),
            )
            .child(each(
                move || {
                    matching.with(|indices| {
                        indices
                            .iter()
                            .take(count.get())
                            .copied()
                            .collect::<Vec<_>>()
                    })
                },
                |index| *index,
                move |index, _| notice_row(notices.with(|all| all[index.get_untracked()].clone())),
            ))
            .child(region(
                move || count.get() < matching.with(Vec::len),
                move |more| {
                    more.then(|| {
                        action(
                            t("Show more"),
                            ButtonVariant::Outline,
                            || false,
                            move || count.update(|count| *count += PAGE_SIZE),
                        )
                    })
                },
            )),
    ))
    .into_element()
}

fn notice_row(entry: Notice) -> AnyElement {
    let open = CollapsibleHandle::new(false);
    let label = format!("{} {}", entry.name, entry.version)
        .trim_end()
        .to_owned();
    let entry = stored(entry);
    view()
        .app_class(tw("flex flex-col gap-2 border-t border-border/50 pt-2"))
        .child(
            view()
                .app_class(tw("flex flex-row flex-wrap items-center gap-2"))
                .child(collapsible_trigger(
                    open,
                    Text::content(label.clone()),
                    text(label),
                    "rounded px-2 py-1 text-sm font-medium hover:bg-muted",
                ))
                .child(
                    text(entry.with(|entry| entry.license.clone()))
                        .app_class(tw("text-xs text-muted-foreground")),
                ),
        )
        .child(region(
            move || open.is_open(),
            move |open| {
                open.then(|| {
                    let entry = entry.get();
                    let link = entry.source.map(|source| {
                        let opener = link_opener_here();
                        action(
                            t("View project source"),
                            ButtonVariant::Outline,
                            || false,
                            move || opener.open(source.clone()),
                        )
                    });
                    view()
                        .app_class(tw("flex flex-col items-start gap-2 p-2"))
                        .child(
                            text(if entry.notice.is_empty() {
                                entry.license
                            } else {
                                entry.notice
                            })
                            .app_class(tw("text-wrap font-mono text-xs text-muted-foreground")),
                        )
                        .child(link)
                })
            },
        ))
        .into_element()
}

fn action(
    label: String,
    variant: ButtonVariant,
    disabled: impl Fn() -> bool + 'static,
    on_press: impl Fn() + 'static,
) -> AnyElement {
    button(
        ButtonContent::Label(label),
        variant,
        ButtonSize::Sm,
        disabled,
        on_press,
    )
    .into_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::BTreeSet, process::Command};

    #[test]
    fn generated_notices_match_the_normal_cargo_tree_for_the_build_target() {
        let output = Command::new(env!("CARGO"))
            .current_dir(env!("CARGO_MANIFEST_DIR"))
            .args([
                "tree",
                "--locked",
                "--offline",
                "--edges",
                "normal",
                "--prefix",
                "none",
                "--format",
                "{p}",
                "--target",
                env!("T3_BUILD_TARGET"),
            ])
            .output()
            .expect("cargo tree");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let tree = String::from_utf8(output.stdout).expect("Cargo output");
        let third_party: BTreeSet<_> = tree
            .lines()
            .filter(|line| !line.contains(env!("CARGO_MANIFEST_DIR")))
            .filter(|line| !line.contains("/rust/crates/"))
            .filter_map(|line| {
                let mut words = line.split_whitespace();
                Some((
                    words.next()?.to_owned(),
                    words.next()?.strip_prefix('v')?.to_owned(),
                ))
            })
            .collect();
        let generated: BTreeSet<_> = notices()
            .into_iter()
            .filter(|entry| !entry.version.is_empty())
            .map(|entry| (entry.name, entry.version))
            .collect();
        assert!(!generated.is_empty());
        assert_eq!(generated, third_party);
    }
}
